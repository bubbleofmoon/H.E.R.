import React, { createContext, useCallback, useContext, useEffect, useLayoutEffect, useRef, useState } from 'react';
import { readTiming } from '../api/timingValues';
import {
  commitSharedSettingsRead, getSettingsWriteGen, hasActiveScheduleWrites, markSharedSettingsReadFailed,
  subscribeSettingsRead,
} from '../api/system';
import {
  ApiRequestError,
  AuthStatusResponse,
  ConversationStateSummary,
  SettingItemView,
  SettingsSearchPolicy,
  captureDesktopTokenFromUrl,
  clearDesktopBearer,
  fetchAuthStatus,
  markSessionChanged,
  getSessionRevision,
  subscribeSession,
  fetchConversationStates,
  fetchQqLoginState,
  fetchReleaseStatus,
  fetchSettingsList,
  isDesktopOrigin,
  isSettingWriteLocked,
  readDesktopBearer,
  resetSettingValue,
  saveSettingValue,
  setUnauthorizedHandler,
  submitLogout,
} from '../api/client';
import { fetchSocialV2Activity } from '../api/config';
import {
  saveRoleMode, saveSocialV2Activity,
  fetchPendingDetailed, fetchStatusDetail, sameSelection, saveMode, selectionOf, withoutExpiredQuestions,
  type ModeSelection, type PendingQueue, type StatusDetail,
} from '../api/run';
import {
  InspectorTarget,
  LEGACY_REDIRECTS,
  NAV_ITEMS,
  PageId,
  pageForPath,
  pathForPage,
  sanitizeNextPath,
} from '../catalog/navigation';

export type ThemeMode = 'light' | 'dark';
export type ToastTone = 'info' | 'success' | 'warn' | 'danger';

export interface ToastItem {
  id: string;
  message: string;
  tone: ToastTone;
  durationMs: number;
  undoLabel?: string;
  onUndo?: () => void;
}

export interface ConfirmRequest {
  title: string;
  description: string;
  confirmLabel?: string;
  danger?: boolean;
  onConfirm: () => Promise<void> | void;
}

interface InspectorEdits {
  busy?: boolean;
  hasValidationErrors?: boolean;
  onSave?: () => Promise<void> | void;
}

interface SettingJump {
  id: number;
  key: string;
  openDrawer: boolean;
}

interface PageEditor {
  busy: boolean;
  label?: string;
}

export interface DirtyEntry {
  revision?: number | object;
  count: number;
  label: string;
  hasValidationErrors?: boolean;
  onSave: () => Promise<void> | void;
  onDiscard: () => void;
}

type SwitchValue = 'active' | 'silent' | boolean;

interface Observation {
  socialPaused: boolean | null;
  statusDetail: StatusDetail | null;
  statusPhase: 'loading' | 'ready' | 'stale' | 'unavailable';
  statusAt: number | null;
  retiredMode: boolean;
}

const initialObservation: Observation = { socialPaused: null, statusDetail: null, statusPhase: 'loading', statusAt: null, retiredMode: false };

interface ConsoleContextValue extends Observation {
  page: PageId;
  activeTabs: Record<string, string>;
  setActiveTab: (pageId: string, tabId: string) => void;
  navigate: (page: PageId, tabId?: string, query?: string) => void;
  navigatePath: (fullPath: string) => void;
  nextPathAfterAuth: string;
  authStatus: AuthStatusResponse | null;
  authLoading: boolean;
  expiredNotice: string | null;
  clearExpiredNotice: () => void;
  authenticate: (submit: () => Promise<void>, destination: string) => Promise<void>;
  refreshAuthAndShell: () => Promise<void>;
  refreshLiveData: () => Promise<SettingItemView[] | null>;
  modeSaving: boolean;
  commitMode: (next: ModeSelection, expected: ModeSelection | 'retired') => Promise<boolean>;
  roleMode: StatusDetail['roleMode'];
  commitSwitch: (next: SwitchValue) => Promise<void>;
  switchSaving: boolean;
  liveDisconnected: boolean;
  signOut: () => Promise<void>;
  theme: ThemeMode;
  toggleTheme: () => void;
  navDrawerOpen: boolean;
  setNavDrawerOpen: (open: boolean) => void;
  paletteOpen: boolean;
  setPaletteOpen: (open: boolean) => void;
  inspector: InspectorTarget;
  setInspector: (target: InspectorTarget) => void;
  setInspectorDirty: (
    dirty: boolean,
    opts?: InspectorEdits,
  ) => void;
  settingJump: SettingJump | null;
  jumpToSetting: (key: string, openDrawer?: boolean) => void;
  runState: string;
  globalMode: string;
  queue: PendingQueue | null;
  pendingLoading: boolean;
  pendingCount: number | null;
  refreshAfterDecision: () => Promise<void>;
  decisionSaving: boolean;
  settledDecisions: ReadonlySet<string>;
  runScheduleDecision: (id: string, submit: () => Promise<unknown>) => Promise<boolean>;
  updateAvailable: string | null;
  qqLoginState: string;
  triggerQqLoginWindow: () => void;
  settings: SettingItemView[];
  settingsAvailable: boolean;
  settingsSearchPolicy: SettingsSearchPolicy | null;
  settingsMutationSeq: number;
  conversations: ConversationStateSummary[];
  saveSetting: (
    setting: string,
    value: unknown,
    confirm?: boolean,
    expectedEndpoint?: string,
    expectedRevision?: string,
  ) => Promise<void>;
  resetSetting: (setting: string, confirm?: boolean, expectedRevision?: string) => Promise<SettingItemView[] | null>;
  toasts: ToastItem[];
  pushToast: (message: string, tone?: ToastTone, undo?: { label: string; run: () => void }) => void;
  dismissToast: (id: string) => void;
  confirmRequest: ConfirmRequest | null;
  confirmBusy: boolean;
  setConfirmBusy: (busy: boolean) => void;
  openConfirm: (req: ConfirmRequest) => void;
  closeConfirm: () => void;
  dirtyEntry: DirtyEntry | null;
  registerEditor: (editor: PageEditor) => () => void;
  savingPage: boolean;
  saveDirtyPage: () => Promise<void>;
  setDirtyEntry: (entry: DirtyEntry | null) => void;
}

const ConsoleContext = createContext<ConsoleContextValue | null>(null);

function readInitialLocation(): { page: PageId; nextPath: string } {
  if (typeof window === 'undefined') {
    return { page: 'overview', nextPath: '/' };
  }
  captureDesktopTokenFromUrl();
  const rawPath = window.location.pathname || '/';
  const redirected = LEGACY_REDIRECTS[rawPath];
  if (redirected) {
    window.history.replaceState(null, '', `${redirected}${window.location.search}`);
  }
  const page = pageForPath(redirected ?? rawPath);
  const params = new URLSearchParams(window.location.search);
  const nextPath = sanitizeNextPath(params.get('next')) ?? '/';
  return { page, nextPath };
}

function readInitialTheme(): ThemeMode {
  if (typeof window === 'undefined') return 'light';
  try {
    const saved = window.localStorage.getItem('herTheme');
    if (saved === 'dark' || saved === 'light') return saved;
  } catch {
    // Ignore storage read failure.
  }
  return window.matchMedia?.('(prefers-color-scheme: dark)').matches ? 'dark' : 'light';
}

function defaultTabsMap(): Record<string, string> {
  const initial: Record<string, string> = {};
  for (const item of NAV_ITEMS) {
    if (item.tabs?.length) {
      initial[item.id] = item.tabs[0].id;
    }
  }
  return initial;
}

export const ConsoleProvider: React.FC<{ children: React.ReactNode }> = ({ children }) => {
  const [{ page: initialPage, nextPath: initialNext }] = useState(readInitialLocation);
  const [page, setPage] = useState<PageId>(initialPage);
  const [nextPathAfterAuth, setNextPathAfterAuth] = useState<string>(initialNext);
  const [activeTabs, setActiveTabs] = useState<Record<string, string>>(defaultTabsMap);
  const [theme, setTheme] = useState<ThemeMode>(readInitialTheme);
  const [navDrawerOpen, setNavDrawerOpen] = useState(false);
  const [paletteOpen, setPaletteOpen] = useState(false);
  const [inspector, setInspectorState] = useState<InspectorTarget>(null);
  const [inspectorDirty, setInspectorDirtyState] = useState(false);
  const inspectorRef = useRef<InspectorTarget>(null);
  const inspectorDirtyRef = useRef(false);
  const inspectorHasErrorsRef = useRef(false);
  const inspectorSaveRef = useRef<(() => Promise<void> | void) | null>(null);
  const inspectorRevisionRef = useRef(0);
  const inspectorBusyRef = useRef(false);
  const jumpIntentRef = useRef(0);
  const [settingJump, setSettingJump] = useState<SettingJump | null>(null);

  useEffect(() => {
    if (!settingJump) return;
    const timer = window.setTimeout(() => setSettingJump(null), 2400);
    return () => window.clearTimeout(timer);
  }, [settingJump]);

  useLayoutEffect(() => {
    inspectorRef.current = inspector;
  }, [inspector]);
  const [authStatus, setAuthStatus] = useState<AuthStatusResponse | null>(null);
  const [authLoading, setAuthLoading] = useState(true);
  const [expiredNotice, setExpiredNotice] = useState<string | null>(null);
  const [observation, setObservation] = useState(initialObservation);
  const { statusDetail, statusPhase, socialPaused } = observation;
  const roleMode = statusPhase === 'ready' && (statusDetail?.roleMode === 'active' || statusDetail?.roleMode === 'silent')
    ? statusDetail.roleMode : null;
  const globalMode = statusDetail?.mode ?? '—';
  const runState = statusPhase === 'loading' ? '检查中'
    : statusPhase === 'unavailable' ? '状态不可用'
    : statusPhase === 'stale' ? '状态已过期'
    : socialPaused === true ? '已暂停'
    : socialPaused === false ? '运行中' : '调度状态未知';
  const [modeSaving, setModeSaving] = useState(false);
  const [lastQueue, setQueue] = useState<PendingQueue | null | undefined>(undefined);
  // A mode switch can retire the entire conversation while earlier polls are in flight.
  const queue = modeSaving ? undefined : lastQueue;
  const pendingSeq = useRef(0);
  const pendingCount = queue?.sources.interactions && queue.sources.reminders ? queue.pending.length : null;
  useEffect(() => {
    if (!queue) return;
    const next = Math.min(...queue.pending.map(item => item.kind === 'question' ? item.expiresAt! : Infinity));
    if (!Number.isFinite(next)) return;
    const timer = window.setTimeout(() => {
      setQueue(current => current === queue ? withoutExpiredQuestions(queue) : current);
    }, Math.max(0, next - Date.now()));
    return () => window.clearTimeout(timer);
  }, [queue]);
  const [updateAvailable, setUpdateAvailable] = useState<string | null>(null);
  const [qqLoginState, setQqLoginState] = useState('unknown');
  const [liveDisconnected, setLiveDisconnected] = useState(false);
  const [settings, setSettings] = useState<SettingItemView[]>([]);
  const settingsRef = useRef<{ generation: string; items: SettingItemView[] } | null>(null);
  const [settingsAvailable, setSettingsAvailable] = useState(false);
  const hadTimingBaseline = useRef(false);
  const [settingsSearchPolicy, setSettingsSearchPolicy] = useState<SettingsSearchPolicy | null>(null);
  const [settingsMutationSeq, setSettingsMutationSeq] = useState(0);
  const [conversations, setConversations] = useState<ConversationStateSummary[]>([]);
  const nextToastId = useRef(0);
  const [toasts, setToasts] = useState<ToastItem[]>([]);
  const [confirmRequest, setConfirmRequest] = useState<ConfirmRequest | null>(null);
  const [confirmBusy, setConfirmBusyState] = useState(false);
  const confirmBusyRef = useRef(false);
  const confirmRef = useRef<ConfirmRequest | null>(null);
  useLayoutEffect(() => {
    confirmRef.current = confirmRequest;
  }, [confirmRequest]);
  const setConfirmBusy = useCallback((busy: boolean) => {
    confirmBusyRef.current = busy;
    setConfirmBusyState(busy);
  }, []);
  const [dirtyEntry, setDirtyEntry] = useState<DirtyEntry | null>(null);
  const dirtyEntryRef = useRef<DirtyEntry | null>(null);
  const editorsRef = useRef(new Set<PageEditor>());
  const editorEpoch = useRef(0);
  const registerEditor = useCallback((editor: PageEditor) => {
    editorsRef.current.add(editor);
    editorEpoch.current++;
    return () => {
      editorsRef.current.delete(editor);
      editorEpoch.current++;
    };
  }, []);
  const savingPageRef = useRef(false);
  const [savingPage, setSavingPage] = useState(false);
  const saveDirtyPage = useCallback(async () => {
    const entry = dirtyEntryRef.current;
    if (!entry || entry.hasValidationErrors || savingPageRef.current) return;
    savingPageRef.current = true;
    setSavingPage(true);
    try {
      await entry.onSave();
    } finally {
      savingPageRef.current = false;
      setSavingPage(false);
    }
  }, []);
  const pageRef = useRef<PageId>(initialPage);
  const activeTabsRef = useRef<Record<string, string>>({});
  const lastPathRef = useRef<string>(
    typeof window !== 'undefined' ? `${window.location.pathname}${window.location.search}` : '/',
  );
  const histIdxRef = useRef<number>(
    typeof window !== 'undefined' && typeof window.history.state?.herHistIdx === 'number'
      ? window.history.state.herHistIdx
      : 0,
  );
  const suppressPopRef = useRef(0);
  const bypassGuardOnceRef = useRef(false);
  const navigationSeqRef = useRef(0);
  const authSeqRef = useRef(0);
  const liveSeqRef = useRef(0);
  const consecutiveLiveFailuresRef = useRef(0);
  const qqEventSeqRef = useRef(0);
  const signingOutRef = useRef(false);

  useLayoutEffect(() => {
    pageRef.current = page;
    activeTabsRef.current = activeTabs;
    dirtyEntryRef.current = dirtyEntry;
  }, [page, activeTabs, dirtyEntry]);

  useEffect(() => {
    const hasUnsavedEdits = Boolean((dirtyEntry && dirtyEntry.count > 0) || inspectorDirty);
    if (!hasUnsavedEdits) return;
    const onBeforeUnload = (event: BeforeUnloadEvent) => {
      event.preventDefault();
      event.returnValue = '';
    };
    window.addEventListener('beforeunload', onBeforeUnload);
    return () => window.removeEventListener('beforeunload', onBeforeUnload);
  }, [dirtyEntry, inspectorDirty]);

  useEffect(() => {
    const root = document.documentElement;
    if (theme === 'dark') {
      root.classList.add('dark');
    } else {
      root.classList.remove('dark');
    }
  }, [theme]);

  const dismissToast = useCallback((id: string) => {
    setToasts((prev) => prev.filter((item) => item.id !== id));
  }, []);

  const pushToast = useCallback(
    (message: string, tone: ToastTone = 'info', undo?: { label: string; run: () => void }) => {
      const id = String(nextToastId.current++);
      const durationMs = tone === 'warn' || tone === 'danger' || Boolean(undo) ? 8000 : 4500;
      setToasts((prev) => [
        ...prev.slice(-3),
        { id, message, tone, durationMs, undoLabel: undo?.label, onUndo: undo?.run },
      ]);
    },
    [],
  );

  const applyNavigation = useCallback((fullPath: string, tabId?: string, replace = false) => {
    setSettingJump(null);
    const url = new URL(fullPath, window.location.origin);
    const redirected = LEGACY_REDIRECTS[url.pathname];
    const targetPathname = redirected ?? url.pathname;
    const nextUrl = `${targetPathname}${url.search}`;
    if (`${window.location.pathname}${window.location.search}` !== nextUrl) {
      navigationSeqRef.current++;
      if (replace) {
        window.history.replaceState(
          { ...(window.history.state ?? {}), herHistIdx: histIdxRef.current },
          '',
          nextUrl,
        );
      } else {
        histIdxRef.current += 1;
        window.history.pushState({ herHistIdx: histIdxRef.current }, '', nextUrl);
      }
    }
    lastPathRef.current = nextUrl;
    const targetPage = pageForPath(targetPathname);
    setPage(targetPage);
    if (tabId) {
      activeTabsRef.current = { ...activeTabsRef.current, [targetPage]: tabId };
      setActiveTabs((prev) => ({ ...prev, [targetPage]: tabId }));
    }
    if (targetPage === 'login') {
      const nextParam = sanitizeNextPath(url.searchParams.get('next'));
      if (nextParam) setNextPathAfterAuth(nextParam);
    }
    setNavDrawerOpen(false);
  }, []);

  const navigateWithGuard = useCallback(
    (fullPath: string, tabId?: string) => {
      const url = new URL(fullPath, window.location.origin);
      const targetPathname = LEGACY_REDIRECTS[url.pathname] ?? url.pathname;
      const targetPage = pageForPath(targetPathname);
      const curDirty = dirtyEntryRef.current;
      const switchingTabWithDirty =
        targetPage === pageRef.current &&
        tabId !== undefined &&
        tabId !== activeTabsRef.current[targetPage];
      if (
        (targetPage !== pageRef.current || switchingTabWithDirty) &&
        targetPage !== 'login' &&
        targetPage !== 'setup' &&
        curDirty &&
        curDirty.count > 0
      ) {
        setConfirmRequest({
          title: '丢弃未保存的更改？',
          description: `${curDirty.label || '当前页面存在未保存更改'}，离开或切换标签页将会丢失这些修改。`,
          confirmLabel: '放弃并离开',
          danger: true,
          onConfirm: () => {
            curDirty.onDiscard();
            dirtyEntryRef.current = null;
            setDirtyEntry(null);
            applyNavigation(fullPath, tabId);
          },
        });
        return;
      }
      applyNavigation(fullPath, tabId);
    },
    [applyNavigation],
  );

  const navigatePath = useCallback(
    (fullPath: string) => {
      navigateWithGuard(fullPath);
    },
    [navigateWithGuard],
  );

  const navigate = useCallback(
    (targetPage: PageId, tabId?: string, query?: string) => {
      const basePath = pathForPage(targetPage);
      const nextUrl = query ? `${basePath}?${query}` : basePath;
      navigateWithGuard(nextUrl, tabId);
    },
    [navigateWithGuard],
  );

  const setActiveTab = useCallback((pageId: string, tabId: string) => {
    setSettingJump(null);
    activeTabsRef.current = { ...activeTabsRef.current, [pageId]: tabId };
    setActiveTabs((prev) => ({ ...prev, [pageId]: tabId }));
  }, []);

  const decisionInFlight = useRef(false);
  const [decisionSaving, setDecisionSaving] = useState(false);
  const [settledDecisions, setSettledDecisions] = useState<ReadonlySet<string>>(() => new Set());
  const runScheduleDecision = useCallback(async (id: string, submit: () => Promise<unknown>) => {
    if (decisionInFlight.current || signingOutRef.current) return false;
    const session = getSessionRevision();
    decisionInFlight.current = true;
    setDecisionSaving(true);
    try {
      await submit();
      if (session !== getSessionRevision() || signingOutRef.current) return false;
      setSettledDecisions(previous => new Set(previous).add(id));
      return true;
    } finally {
      if (session === getSessionRevision()) {
        decisionInFlight.current = false;
        setDecisionSaving(false);
      }
    }
  }, []);

  useEffect(() => subscribeSession(() => {
    decisionInFlight.current = false;
    setDecisionSaving(false);
    setSettledDecisions(new Set());
    liveSeqRef.current++;
    pendingSeq.current++;
    setQueue(undefined);
    setObservation(initialObservation);
  }), []);

  const refreshAfterDecision = useCallback(async () => {
    const seq = ++pendingSeq.current;
    setQueue(undefined);
    // The decision is committed. Only the read can be retried.
    const next = await fetchPendingDetailed().catch(() => null);
    if (seq !== pendingSeq.current || signingOutRef.current) return;
    setQueue(next && withoutExpiredQuestions(next));
    if (!next?.sources.reminders || !next.sources.interactions) pushToast('审批已处理，待办未能完整刷新，请刷新总览。', 'warn');
  }, [pushToast]);

  const latestObservation = useRef<Promise<{ status: StatusDetail | undefined; paused: boolean | null } | undefined> | null>(null);

  useLayoutEffect(() => {
    return subscribeSettingsRead((rows, writing) => {
      if (!writing || signingOutRef.current) return;
      settingsRef.current = rows ? { generation: getSettingsWriteGen(), items: rows } : null;
      setSettingsAvailable(rows !== null);
      if (!rows) return;
      // Keep the verified post-write snapshot even if the dashboard refresh fails.
      hadTimingBaseline.current = true;
      setSettings(rows);
    });
  }, []);

  const refreshLiveData = useCallback(async () => {
    if (signingOutRef.current) return null;
    const session = getSessionRevision();
    const seq = ++liveSeqRef.current;
    const queueRequest = ++pendingSeq.current;
    const generation = hasActiveScheduleWrites() ? null : getSettingsWriteGen();
    // A poll during publication cannot replace or invalidate its verified receipt.
    if (generation !== null) settingsRef.current = null;
    const qqEpoch = qqEventSeqRef.current;
    const current = () => seq === liveSeqRef.current && !signingOutRef.current && session === getSessionRevision();
    const statusRead = fetchStatusDetail();
    const pendingRead = fetchPendingDetailed();
    // Do not leave settled questions or stale mode controls usable while another source is slow.
    const observe = async () => {
      const [result] = await Promise.allSettled([statusRead]);
      if (!current()) return;
      const status = result.status === 'fulfilled' ? result.value : undefined;
      const paused = typeof status?.socialV2Paused === 'boolean' ? status.socialV2Paused : null;
      if (status) {
        setObservation({ statusDetail: status, socialPaused: paused, statusPhase: 'ready', statusAt: Date.now(), retiredMode: false });
      } else {
        const error = result.status === 'rejected' ? result.reason : undefined;
        if (error instanceof ApiRequestError && error.status === 401) return;
        const retiredMode = error instanceof ApiRequestError && error.status === 500 &&
          error.payload.ok === false && error.payload.retiredMode === true;
        setObservation(previous => ({
          ...previous, retiredMode, socialPaused: null, statusPhase: previous.statusDetail ? 'stale' : 'unavailable',
        }));
      }
      if (paused !== null) return { status, paused };
      const [activity] = await Promise.allSettled([fetchSocialV2Activity()]);
      if (!current()) return;
      if (activity.status === 'fulfilled' && activity.value?.ok !== false && typeof activity.value?.paused === 'boolean') {
        const verified = activity.value.paused;
        setObservation(previous => ({ ...previous, socialPaused: verified }));
        return { status, paused: verified };
      }
      return { status, paused: null };
    };
    const observationRead = observe();
    latestObservation.current = observationRead;
    const publishPending = async () => {
      const [result] = await Promise.allSettled([pendingRead]);
      if (current() && queueRequest === pendingSeq.current) {
        setQueue(result.status === 'fulfilled' ? withoutExpiredQuestions(result.value) : null);
      }
    };
    const pendingUpdate = publishPending();
    const results = await Promise.allSettled([
      statusRead, pendingRead, fetchSettingsList(), fetchConversationStates(), fetchQqLoginState(), fetchReleaseStatus(),
    ]);
    const [statusRes, , settingsRes, statesRes, qqRes, releasesRes] = results;
    const [observed] = await Promise.all([observationRead, pendingUpdate]);
    if (!current()) return null;
    const hasUnauthorized = results.some(result => result.status === 'rejected' &&
      result.reason instanceof ApiRequestError && result.reason.status === 401);
    const anyFulfilled = typeof observed?.paused === 'boolean' || results.some(result => result.status === 'fulfilled');

    if (hasUnauthorized) {
      consecutiveLiveFailuresRef.current = 0;
      setLiveDisconnected(false);
      setObservation(initialObservation);
      setQueue(undefined);
      return null;
    } else if (anyFulfilled) {
      consecutiveLiveFailuresRef.current = 0;
      setLiveDisconnected(false);
    } else {
      consecutiveLiveFailuresRef.current += 1;
      if (consecutiveLiveFailuresRef.current >= 2) {
        setLiveDisconnected(true);
      }
    }

    const fallbackUpdate = statusRes.status === 'fulfilled' && typeof statusRes.value.updateAvailable === 'string'
      ? statusRes.value.updateAvailable || null : null;
    if (releasesRes.status === 'fulfilled') {
      const tag = releasesRes.value.available?.tag;
      setUpdateAvailable(typeof tag === 'string' && tag ? tag : fallbackUpdate);
    } else if (statusRes.status === 'fulfilled') {
      setUpdateAvailable(fallbackUpdate);
    }

    let verifiedRows: SettingItemView[] | null = null;
    if (generation !== null && generation === getSettingsWriteGen() && !hasActiveScheduleWrites()) {
      const response = settingsRes.status === 'fulfilled' ? settingsRes.value : null;
      const rows = response?.settings;
      const checked = Boolean(response?.ok && !response.storeError && Array.isArray(rows));
      const complete = checked && Boolean(readTiming(rows ?? null));
      // A fallback value after a store error must never make a pending draft look saved.
      const usable = checked && (complete || !hadTimingBaseline.current);
      settingsRef.current = usable && rows ? { generation, items: rows } : null;
      setSettingsAvailable(usable);
      setSettingsSearchPolicy(usable ? response?.searchPolicy ?? null : null);
      if (complete && response) {
        hadTimingBaseline.current = true;
        commitSharedSettingsRead(response, generation);
      } else {
        markSharedSettingsReadFailed(generation);
      }
      if (usable && rows) {
        verifiedRows = rows;
        setSettings(rows);
      }
    }

    if (statesRes.status === 'fulfilled') {
      const raw = statesRes.value;
      const listRaw = Array.isArray(raw.conversations)
        ? raw.conversations
        : Array.isArray(raw.states)
          ? raw.states
          : [];
      const mapped: ConversationStateSummary[] = listRaw
        .filter((item): item is Record<string, unknown> => Boolean(item && typeof item === 'object'))
        .map((item) => ({
          key: String(item.key ?? item.conversation ?? ''),
          name: typeof item.name === 'string' ? item.name : undefined,
          phase: typeof item.phase === 'string' ? item.phase : undefined,
          unread:
            typeof item.unreadCount === 'number'
              ? item.unreadCount
              : typeof item.unread === 'number'
                ? item.unread
                : undefined,
          nextWakeAt: typeof item.nextWakeAt === 'number' ? item.nextWakeAt : undefined,
        }))
        .filter((item) => item.key.length > 0);
      setConversations(mapped);
    }

    if (
      qqEpoch === qqEventSeqRef.current &&
      qqRes.status === 'fulfilled' &&
      typeof qqRes.value.state === 'string'
    ) {
      setQqLoginState(qqRes.value.state);
    }
    return verifiedRows;
  }, []);

  const readLiveData = useCallback(async () => {
    const session = getSessionRevision();
    void refreshLiveData();
    // If another poll wins, verify the write against that newer read in this session.
    while (!signingOutRef.current && session === getSessionRevision()) {
      const request = latestObservation.current;
      const accepted = await request;
      if (request === latestObservation.current) return accepted;
    }
  }, [refreshLiveData]);
  const modeInFlight = useRef(false);
  const commitMode = useCallback(async (next: ModeSelection, expected: ModeSelection | 'retired') => {
    if (modeInFlight.current || signingOutRef.current) return false;
    const repair = expected === 'retired';
    const matches = (actual: ModeSelection) => repair ? actual.mode === next.mode : sameSelection(actual, next);
    const session = getSessionRevision();
    const current = () => session === getSessionRevision() && !signingOutRef.current;
    modeInFlight.current = true;
    setModeSaving(true);
    try {
      let acknowledged = false;
      let rejection: ApiRequestError | undefined;
      try {
        acknowledged = matches(await saveMode(next, expected));
      } catch (error) {
        // A lost reply may follow a successful commit. Verify by reading, never replaying.
        if (error instanceof ApiRequestError && error.status >= 400 && error.status !== 408 && error.status < 500) {
          rejection = error;
        }
      }
      if (!current()) return false;
      setQueue(undefined);
      const observed = (await readLiveData())?.status;
      if (!current()) return false;
      if (rejection) {
        const conflict = repair ? '修复条件已变更，请核对当前模式。' : '参与模式或预设已在别处变更，已保留草稿。';
        pushToast(rejection.status === 409 ? conflict : rejection.message, 'danger');
        return false;
      }
      if (!observed || !matches(selectionOf(observed))) {
        const uncertain = repair ? '未确认修复结果，请刷新后检查。' : '未确认参与模式，已保留草稿。请先刷新检查。';
        pushToast(acknowledged ? '模式已提交，当前状态未能核实。请刷新后检查。' : uncertain, 'warn');
        return false;
      }
      pushToast(acknowledged ? '参与模式已保存。' : '已重新读取并确认参与模式。', 'success');
      return true;
    } finally {
      if (session === getSessionRevision()) {
        modeInFlight.current = false;
        setModeSaving(false);
      }
    }
  }, [pushToast, readLiveData]);

  const switchInFlight = useRef(false);
  const [switchSaving, setSwitchSaving] = useState(false);
  useEffect(() => subscribeSession(() => {
    modeInFlight.current = false;
    setModeSaving(false);
    switchInFlight.current = false;
    setSwitchSaving(false);
  }), []);
  const commitSwitch = useCallback(async (next: SwitchValue) => {
    if (switchInFlight.current || signingOutRef.current) return;
    let write: () => Promise<unknown>;
    if (typeof next === 'boolean') {
      if (socialPaused === null || socialPaused === next) return;
      write = () => saveSocialV2Activity(next, socialPaused);
    } else {
      if (roleMode === null || roleMode === next) return;
      write = () => saveRoleMode(next, roleMode);
    }
    const session = getSessionRevision();
    const current = () => session === getSessionRevision() && !signingOutRef.current;
    switchInFlight.current = true;
    setSwitchSaving(true);
    try {
      let failed = false;
      let failure: unknown;
      try {
        await write();
      } catch (error) {
        failed = true;
        failure = error;
      }
      if (!current()) return;
      // Even a failed request can have committed the pause before reminder maintenance failed.
      const observed = await readLiveData();
      if (!current()) return;
      const actual = typeof next === 'boolean' ? observed?.paused : observed?.status?.roleMode;
      if (failure instanceof ApiRequestError && failure.status === 409) {
        pushToast('状态已在别处变更，请核对后再操作。', 'danger');
      } else if (actual !== next) {
        pushToast('未能核实开关状态，请刷新后检查。', 'warn');
      } else if (failed && failure instanceof ApiRequestError) {
        pushToast(typeof next === 'boolean'
          ? '暂停状态已核实，但操作报错。请检查提醒处理是否失败。'
          : '操作报错，已重新读取并核实静默状态。', 'danger');
      } else if (failed) {
        pushToast('未收到确认，已重新读取并核实开关状态。', 'warn');
      } else {
        pushToast(typeof next === 'boolean'
          ? next ? '已暂停二代仿真调度' : '已恢复二代仿真调度'
          : next === 'silent' ? '已开启全局静默模式' : '已恢复全局活跃响应', 'success');
      }
    } finally {
      if (session === getSessionRevision()) {
        switchInFlight.current = false;
        setSwitchSaving(false);
      }
    }
  }, [socialPaused, roleMode, pushToast, readLiveData]);

  const cancelRefresh = useCallback(() => {
    authSeqRef.current++;
    liveSeqRef.current++;
    pendingSeq.current++;
    settingsRef.current = null;
  }, []);

  const clearSession = useCallback(() => {
    hadTimingBaseline.current = false;
    modeInFlight.current = false;
    setModeSaving(false);
    switchInFlight.current = false;
    setSwitchSaving(false);
    setObservation(initialObservation);
    setQueue(undefined);
    settingsRef.current = null;
    setSettingJump(null);
    setConfirmRequest(null);
    setPaletteOpen(false);
    setSettingsAvailable(false);
    setSettingsSearchPolicy(null);
    setSettings([]);
    setAuthStatus((prev) => (prev ? { ...prev, authenticated: false, authKind: null } : prev));
    consecutiveLiveFailuresRef.current = 0;
    setLiveDisconnected(false);
  }, []);

  const refreshAuthAndShell = useCallback(async (destination?: string, entry = navigationSeqRef.current) => {
    if (signingOutRef.current) return;
    const seq = ++authSeqRef.current;
    setAuthLoading(true);
    try {
      const status = await fetchAuthStatus();
      if (seq !== authSeqRef.current) return;
      const { pathname, search } = window.location;
      const onAuthPage = pathname === '/login' || pathname === '/setup';
      if (onAuthPage && entry !== navigationSeqRef.current) return;
      setAuthStatus(status);
      if (!status.authenticated) {
        liveSeqRef.current++;
        setObservation(initialObservation);
        pendingSeq.current++;
        setQueue(undefined);
        settingsRef.current = null;
      }
      if (!status.passwordSet && !isDesktopOrigin()) {
        if (pathname !== '/setup') navigate('setup');
        return;
      }
      if (!status.authenticated) {
        if (!onAuthPage) {
          const safe = sanitizeNextPath(pathname + search) ?? '/';
          navigate('login', undefined, `next=${encodeURIComponent(safe)}`);
        } else if (destination !== undefined) {
          pushToast('未能确认浏览器会话，请重新登录', 'warn');
          if (pathname === '/setup') navigate('login');
        }
        return;
      }
      if (onAuthPage) {
        if (destination !== undefined) {
          pushToast(pathname === '/setup' ? '已完成管理员密码初始化并登录' : '管理员密码验证成功', 'success');
        }
        const next = destination ?? new URLSearchParams(search).get('next');
        navigatePath(sanitizeNextPath(next) ?? '/');
      }
      consecutiveLiveFailuresRef.current = 0;
      setLiveDisconnected(false);
      await refreshLiveData();
    } catch {
      if (seq !== authSeqRef.current) return;
      if (readDesktopBearer()) {
        await refreshLiveData();
      } else if (destination !== undefined && entry === navigationSeqRef.current) {
        pushToast('无法确认浏览器会话，请刷新页面重试', 'warn');
      }
    } finally {
      if (seq === authSeqRef.current) setAuthLoading(false);
    }
  }, [navigate, navigatePath, pushToast, refreshLiveData]);

  const authenticate = useCallback(async (submit: () => Promise<void>, destination: string) => {
    if (signingOutRef.current) return;
    const seq = ++authSeqRef.current;
    const entry = navigationSeqRef.current;
    setAuthLoading(false);
    try {
      await submit();
    } catch (err) {
      // A discarded form no longer owns the error or its redirect.
      if (seq === authSeqRef.current && entry === navigationSeqRef.current) throw err;
      return;
    }
    if (seq === authSeqRef.current) await refreshAuthAndShell(destination, entry);
  }, [refreshAuthAndShell]);

  useEffect(() => {
    setUnauthorizedHandler(() => {
      if (signingOutRef.current) return;
      cancelRefresh();
      markSessionChanged();
      setAuthLoading(false);
      clearSession();
      const current = `${window.location.pathname}${window.location.search}`;
      const safe = sanitizeNextPath(current) ?? '/';
      setExpiredNotice('会话已过期，请重新登录');
      navigate('login', undefined, `next=${encodeURIComponent(safe)}`);
    });
    return () => setUnauthorizedHandler(null);
  }, [cancelRefresh, clearSession, navigate]);

  const isAuthenticated = authStatus?.authenticated === true;
  const isAuthRoute = page === 'login' || page === 'setup';

  useEffect(() => {
    if (!isAuthenticated || isAuthRoute) return undefined;
    let polling = false;
    const timer = window.setInterval(() => {
      if (!polling && !document.hidden && !signingOutRef.current) {
        polling = true;
        void refreshLiveData().finally(() => { polling = false; });
      }
    }, 15_000);
    const onVisibility = () => {
      if (!document.hidden && !signingOutRef.current) {
        void refreshLiveData();
      }
    };
    document.addEventListener('visibilitychange', onVisibility);
    return () => {
      window.clearInterval(timer);
      document.removeEventListener('visibilitychange', onVisibility);
    };
  }, [isAuthenticated, isAuthRoute, refreshLiveData]);

  useEffect(() => {
    let cancelled = false;
    void Promise.resolve().then(() => {
      if (!cancelled) {
        void refreshAuthAndShell();
      }
    });
    return () => {
      cancelled = true;
      cancelRefresh();
    };
  }, [cancelRefresh, refreshAuthAndShell]);

  useEffect(() => {
    if (typeof window !== 'undefined' && typeof window.history.state?.herHistIdx !== 'number') {
      window.history.replaceState(
        { ...(window.history.state ?? {}), herHistIdx: histIdxRef.current },
        '',
        `${window.location.pathname}${window.location.search}`,
      );
    }

    const onPopState = () => {
      if (suppressPopRef.current > 0) {
        suppressPopRef.current -= 1;
        return;
      }

      if (!confirmBusyRef.current) {
        setConfirmRequest(null);
      }

      const raw = window.location.pathname || '/';
      const redirected = LEGACY_REDIRECTS[raw];
      const resolvedPath = `${redirected ?? raw}${window.location.search}`;
      const targetPage = pageForPath(redirected ?? raw);
      const targetIdx =
        typeof window.history.state?.herHistIdx === 'number'
          ? window.history.state.herHistIdx
          : null;

      const confirmed = bypassGuardOnceRef.current;
      bypassGuardOnceRef.current = false;
      const curDirty = dirtyEntryRef.current;
      const hasPageDirty = Boolean(curDirty && curDirty.count > 0);
      const hasDrawerDirty =
        (targetPage === 'login' || targetPage === 'setup') && inspectorDirtyRef.current;

      if (!confirmed && targetPage !== pageRef.current && (hasPageDirty || hasDrawerDirty)) {
        const currentIdx = histIdxRef.current;
        const deltaToCurrent =
          targetIdx !== null && targetIdx !== currentIdx ? currentIdx - targetIdx : 1;

        suppressPopRef.current += 1;
        window.history.go(deltaToCurrent);

        const label = hasPageDirty
          ? curDirty?.label || '当前页面存在未保存更改'
          : '右侧抽屉中有未保存的设置修改';

        if (!confirmBusyRef.current) {
          setConfirmRequest({
            title: '丢弃未保存的更改？',
            description: `${label}，浏览器后退/前进将会丢失这些修改。`,
            confirmLabel: '放弃并离开',
            danger: true,
            onConfirm: () => {
              if (histIdxRef.current !== currentIdx) return;
              if (hasPageDirty && curDirty) {
                curDirty.onDiscard();
                dirtyEntryRef.current = null;
                setDirtyEntry(null);
              }
              if (hasDrawerDirty) {
                inspectorDirtyRef.current = false;
                inspectorHasErrorsRef.current = false;
                inspectorSaveRef.current = null;
                setInspectorDirtyState(false);
                setInspectorState(null);
              }
              bypassGuardOnceRef.current = true;
              window.history.go(-deltaToCurrent);
            },
          });
        }
        return;
      }

      if (targetIdx !== null) {
        histIdxRef.current = targetIdx;
      }
      if (redirected) {
        window.history.replaceState(
          { ...(window.history.state ?? {}), herHistIdx: histIdxRef.current },
          '',
          resolvedPath,
        );
      }
      navigationSeqRef.current++;
      lastPathRef.current = resolvedPath;
      setPage(targetPage);
    };
    window.addEventListener('popstate', onPopState);
    return () => window.removeEventListener('popstate', onPopState);
  }, []);

  useEffect(() => {
    const fallbackBanner = document.getElementById('her-qq-login');
    if (fallbackBanner) {
      fallbackBanner.remove();
    }
    window.herQqLogin = (state: string) => {
      const preHydration = document.getElementById('her-qq-login');
      if (preHydration) {
        preHydration.remove();
      }
      qqEventSeqRef.current += 1;
      setQqLoginState(state || 'unknown');
    };
  }, []);

  const openConfirm = useCallback((req: ConfirmRequest) => {
    confirmBusyRef.current = false;
    setConfirmBusyState(false);
    setConfirmRequest(req);
  }, []);

  const closeConfirm = useCallback(() => {
    confirmBusyRef.current = false;
    setConfirmBusyState(false);
    setConfirmRequest(null);
  }, []);

  const setInspectorDirty = useCallback(
    (
      dirty: boolean,
      opts?: InspectorEdits,
    ) => {
      inspectorRevisionRef.current++;
      inspectorBusyRef.current = Boolean(opts?.busy);
      inspectorDirtyRef.current = dirty;
      setInspectorDirtyState(dirty);
      inspectorHasErrorsRef.current = Boolean(opts?.hasValidationErrors);
      inspectorSaveRef.current = opts?.onSave ?? null;
    },
    [],
  );

  const setInspector = useCallback((target: InspectorTarget) => {
    const cur = inspectorRef.current;
    const sameTarget =
      cur === target ||
      (cur !== null &&
        target !== null &&
        cur.kind === target.kind &&
        (cur.kind === 'setting'
          ? cur.key === (target as { kind: 'setting'; key: string }).key
          : cur.id === (target as { id: string }).id));
    if (sameTarget) {
      return;
    }
    if (cur !== null && inspectorDirtyRef.current) {
      openConfirm({
        title: '丢弃未保存的检视修改？',
        description: '当前右侧抽屉中存在尚未保存的修改，切换或关闭将会丢失这些修改。',
        confirmLabel: '丢弃并继续',
        danger: true,
        onConfirm: () => {
          inspectorDirtyRef.current = false;
          inspectorHasErrorsRef.current = false;
          inspectorSaveRef.current = null;
          setInspectorDirtyState(false);
          setInspectorState(target);
        },
      });
      return;
    }
    inspectorDirtyRef.current = false;
    inspectorHasErrorsRef.current = false;
    inspectorSaveRef.current = null;
    setInspectorDirtyState(false);
    setInspectorState(target);
  }, [openConfirm]);

  const composingTarget = useRef<EventTarget | null>(null);
  useEffect(() => {
    const start = (event: CompositionEvent) => { composingTarget.current = event.target; };
    const end = (event: Event) => {
      if (composingTarget.current === event.target) composingTarget.current = null;
    };
    window.addEventListener('compositionstart', start, true);
    window.addEventListener('compositionend', end, true);
    window.addEventListener('blur', end, true);
    return () => {
      window.removeEventListener('compositionstart', start, true);
      window.removeEventListener('compositionend', end, true);
      window.removeEventListener('blur', end, true);
    };
  }, []);

  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.isComposing || event.keyCode === 229 || composingTarget.current === event.target) return;
      const key = event.key.toLowerCase();
      if (document.querySelector('dialog[open][data-turn-inspection]')) {
        if ((event.ctrlKey || event.metaKey) && (key === 'k' || key === 's')) event.preventDefault();
        return;
      }
      if ((event.ctrlKey || event.metaKey) && key === 'k') {
        if (pageRef.current === 'login' || pageRef.current === 'setup') {
          return;
        }
        event.preventDefault();
        setPaletteOpen((prev) => !prev);
      } else if ((event.ctrlKey || event.metaKey) && !event.altKey && key === 's') {
        if (pageRef.current === 'login' || pageRef.current === 'setup') {
          return;
        }
        event.preventDefault();
        if (confirmRequest || paletteOpen) {
          return;
        }
        if (inspectorRef.current !== null && inspectorDirtyRef.current) {
          if (!inspectorHasErrorsRef.current) {
            void inspectorSaveRef.current?.();
          }
          return;
        }
        const curDirty = dirtyEntryRef.current;
        if (curDirty && curDirty.count > 0 && !curDirty.hasValidationErrors) {
          void saveDirtyPage();
        }
      } else if (event.key === 'Escape') {
        if (paletteOpen) {
          setPaletteOpen(false);
        } else if (confirmRequest) {
          if (!confirmBusy && !confirmBusyRef.current) setConfirmRequest(null);
        } else if (inspector) {
          setInspector(null);
        } else if (navDrawerOpen) {
          setNavDrawerOpen(false);
        }
      }
    };
    window.addEventListener('keydown', onKeyDown);
    return () => window.removeEventListener('keydown', onKeyDown);
  }, [confirmBusy, confirmRequest, inspector, navDrawerOpen, paletteOpen, saveDirtyPage, setInspector]);

  const toggleTheme = useCallback(() => {
    setTheme((prev) => {
      const next: ThemeMode = prev === 'light' ? 'dark' : 'light';
      try {
        window.localStorage.setItem('herTheme', next);
      } catch {
        // Ignore storage write failure.
      }
      return next;
    });
  }, []);

  const clearExpiredNotice = useCallback(() => {
    setExpiredNotice(null);
  }, []);

  const signOut = useCallback(async () => {
    if (signingOutRef.current) return;
    signingOutRef.current = true;
    cancelRefresh();
    setAuthLoading(false);
    try {
      await submitLogout();
    } catch (err) {
      if (!isDesktopOrigin()) {
        pushToast(
          err instanceof Error && err.message ? err.message : '退出登录失败，请稍后重试',
          'danger',
        );
        return;
      }
      // The desktop bearer is discarded below even when logout could not reach
      // the server. Fence delayed work and clear session-scoped listeners first.
      markSessionChanged();
    } finally {
      signingOutRef.current = false;
    }
    clearDesktopBearer();
    clearSession();
    inspectorDirtyRef.current = false;
    inspectorHasErrorsRef.current = false;
    inspectorSaveRef.current = null;
    setInspectorDirtyState(false);
    setInspectorState(null);
    pushToast('已退出浏览器会话', 'info');
    navigate('login');
  }, [cancelRefresh, clearSession, navigate, pushToast]);

  const triggerQqLoginWindow = useCallback(() => {
    if (window.ipc) {
      window.ipc.postMessage('qq-login');
      pushToast('已请求打开 QQ 登录窗口', 'info');
    } else {
      pushToast('请在宿主设备或桌面应用中完成 QQ 登录', 'warn');
    }
  }, [pushToast]);

  const jumpToSetting = useCallback(
    (key: string, openDrawer = true) => {
      const intent = ++jumpIntentRef.current;
      const unavailable = () => pushToast('设置或编辑状态已变化，请刷新后重新定位。', 'warn');
      const currentTarget = () => {
        const snapshot = settingsRef.current;
        if (!snapshot || signingOutRef.current || hasActiveScheduleWrites() ||
            snapshot.generation !== getSettingsWriteGen() ||
            savingPageRef.current || inspectorBusyRef.current || isSettingWriteLocked(key) ||
            Array.from(editorsRef.current).some(editor => editor.busy)) return;
        // fetchSettingsList has already excluded retired and non-global entries.
        const matches = snapshot.items.filter(item => item.key === key);
        return matches.length === 1 ? matches[0] : undefined;
      };
      const target = currentTarget();
      if (!target || !isAuthenticated || confirmRef.current || confirmBusyRef.current) {
        unavailable();
        return;
      }

      const auth = authSeqRef.current;
      const nav = navigationSeqRef.current;
      const page = pageRef.current;
      const tab = activeTabsRef.current[page];
      const dirty = dirtyEntryRef.current;
      const epoch = editorEpoch.current;
      const localDrafts = Array.from(editorsRef.current, editor => editor.label).filter(Boolean);
      const drawer = inspectorRef.current;
      const revision = inspectorRevisionRef.current;
      const keepDrawer = openDrawer && drawer?.kind === 'setting' && drawer.key === key;
      const discardDrawer = !keepDrawer && inspectorDirtyRef.current;
      const discardPage = dirty && dirty.count > 0 && !(page === 'settings' && tab === 'registry');

      const locate = () => {
        if (discardPage) {
          dirty.onDiscard();
          setDirtyEntry(null);
        }
        if (!keepDrawer) {
          setInspectorDirty(false);
          setInspectorState(openDrawer ? { kind: 'setting', key } : null);
        }
        applyNavigation(pathForPage('settings'), 'registry');
        setSettingJump({ key, openDrawer, id: intent });
        setPaletteOpen(false);
      };
      if (!discardPage && !discardDrawer && !localDrafts.length) return locate();

      const editors = [...localDrafts, discardPage && (dirty.label || '页面草稿'), discardDrawer && '抽屉草稿'];
      const request: ConfirmRequest = {
        title: '放弃未保存的更改？',
        description: `定位到 ${key} 将放弃${editors.filter(Boolean).join('和')}。`,
        confirmLabel: '放弃并定位',
        danger: true,
        onConfirm: () => {
          if (confirmRef.current !== request || jumpIntentRef.current !== intent) return;
          jumpIntentRef.current++;
          const latest = currentTarget();
          if (!latest || latest.editRevision !== target.editRevision ||
              latest.kind.type !== target.kind.type || latest.managedBy !== target.managedBy ||
              authSeqRef.current !== auth || navigationSeqRef.current !== nav ||
              pageRef.current !== page || activeTabsRef.current[page] !== tab ||
              editorEpoch.current !== epoch || inspectorRef.current !== drawer ||
              (dirtyEntryRef.current?.revision ?? dirtyEntryRef.current) !== (dirty?.revision ?? dirty) ||
              dirtyEntryRef.current?.count !== dirty?.count ||
              inspectorRevisionRef.current !== revision) {
            unavailable();
            return;
          }
          locate();
        },
      };
      openConfirm(request);
    },
    [applyNavigation, isAuthenticated, openConfirm, pushToast, setInspectorDirty],
  );

  const saveSetting = useCallback(
    async (
      setting: string,
      value: unknown,
      confirm = false,
      expectedEndpoint?: string,
      expectedRevision?: string,
    ) => {
      const session = getSessionRevision();
      const res = await saveSettingValue(setting, value, confirm, expectedEndpoint, expectedRevision);
      if (session !== getSessionRevision()) return;
      await refreshLiveData();
      if (session !== getSessionRevision()) return;
      setSettingsMutationSeq((s) => s + 1);
      if (typeof res.wakeRefreshError === 'string' && res.wakeRefreshError) {
        pushToast(`已保存设置 ${setting}（唤醒计划刷新失败：${res.wakeRefreshError}）`, 'warn');
      } else {
        pushToast(`已保存设置 ${setting}`, 'success');
      }
    },
    [pushToast, refreshLiveData],
  );

  const resetSetting = useCallback(
    async (setting: string, confirm = false, expectedRevision?: string) => {
      const session = getSessionRevision();
      const res = await resetSettingValue(setting, confirm, expectedRevision);
      if (session !== getSessionRevision()) return null;
      const verified = await refreshLiveData();
      if (session !== getSessionRevision()) return null;
      setSettingsMutationSeq((s) => s + 1);
      if (typeof res.wakeRefreshError === 'string' && res.wakeRefreshError) {
        pushToast(`已恢复默认设置 ${setting}（唤醒计划刷新失败：${res.wakeRefreshError}）`, 'warn');
      } else {
        pushToast(`已恢复默认设置 ${setting}`, 'success');
      }
      return verified;
    },
    [pushToast, refreshLiveData],
  );

  return (
    <ConsoleContext.Provider
      value={{
        page,
        activeTabs,
        setActiveTab,
        navigate,
        navigatePath,
        nextPathAfterAuth,
        authStatus,
        authLoading,
        expiredNotice,
        clearExpiredNotice,
        authenticate,
        refreshAuthAndShell,
        refreshLiveData,
        modeSaving,
        commitMode,
        roleMode, commitSwitch, switchSaving,
        liveDisconnected,
        signOut,
        theme,
        toggleTheme,
        navDrawerOpen,
        setNavDrawerOpen,
        paletteOpen,
        setPaletteOpen,
        inspector,
        setInspector,
        setInspectorDirty,
        settingJump,
        jumpToSetting,
        ...observation,
        runState,
        globalMode,
        queue: queue ?? null,
        pendingLoading: queue === undefined,
        pendingCount,
        refreshAfterDecision,
        decisionSaving, settledDecisions, runScheduleDecision,
        updateAvailable,
        qqLoginState,
        triggerQqLoginWindow,
        settings,
        settingsAvailable: settingsAvailable && isAuthenticated,
        settingsSearchPolicy,
        settingsMutationSeq,
        conversations,
        saveSetting,
        resetSetting,
        toasts,
        pushToast,
        dismissToast,
        confirmRequest,
        confirmBusy,
        setConfirmBusy,
        openConfirm,
        closeConfirm,
        dirtyEntry,
        savingPage,
        saveDirtyPage,
        setDirtyEntry,
        registerEditor,
      }}
    >
      {children}
    </ConsoleContext.Provider>
  );
};

export function useConsole(): ConsoleContextValue {
  const ctx = useContext(ConsoleContext);
  if (!ctx) {
    throw new Error('useConsole must be used inside ConsoleProvider');
  }
  return ctx;
}

// Page-local forms can have drafts or in-flight work even without a sticky save bar.
export function usePageEditor(busy: boolean, draft: { label: string } | null = null) {
  const { registerEditor } = useConsole();
  useLayoutEffect(() => {
    if (busy || draft) return registerEditor({ busy, label: draft?.label });
  }, [busy, draft, registerEditor]);
}
