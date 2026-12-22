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
  fetchConsoleStatus,
  fetchConversationStates,
  fetchPendingItems,
  fetchQqLoginState,
  fetchReleaseStatus,
  fetchSettingsList,
  isDesktopOrigin,
  readDesktopBearer,
  resetSettingValue,
  saveSettingValue,
  setUnauthorizedHandler,
  submitLogout,
} from '../api/client';
import { canonicalMode } from '../utils/participationMode';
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

export interface DirtyEntry {
  count: number;
  label: string;
  hasValidationErrors?: boolean;
  onSave: () => Promise<void> | void;
  onDiscard: () => void;
}

interface ConsoleContextValue {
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
  refreshLiveData: () => Promise<void>;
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
    opts?: { hasValidationErrors?: boolean; onSave?: () => Promise<void> | void },
  ) => void;
  highlightedKey: string | null;
  jumpToSetting: (key: string, openDrawer?: boolean) => void;
  runState: string;
  globalMode: string;
  pendingCount: number;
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
  resetSetting: (setting: string, confirm?: boolean, expectedRevision?: string) => Promise<void>;
  toasts: ToastItem[];
  pushToast: (message: string, tone?: ToastTone, undo?: { label: string; run: () => void }) => void;
  dismissToast: (id: string) => void;
  confirmRequest: ConfirmRequest | null;
  confirmBusy: boolean;
  setConfirmBusy: (busy: boolean) => void;
  openConfirm: (req: ConfirmRequest) => void;
  closeConfirm: () => void;
  dirtyEntry: DirtyEntry | null;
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
  const [highlightedKey, setHighlightedKey] = useState<string | null>(null);

  useEffect(() => {
    inspectorRef.current = inspector;
  }, [inspector]);
  const [authStatus, setAuthStatus] = useState<AuthStatusResponse | null>(null);
  const [authLoading, setAuthLoading] = useState(true);
  const [expiredNotice, setExpiredNotice] = useState<string | null>(null);
  const [runState, setRunState] = useState('检查中');
  const [globalMode, setGlobalMode] = useState('—');
  const [pendingCount, setPendingCount] = useState(0);
  const [updateAvailable, setUpdateAvailable] = useState<string | null>(null);
  const [qqLoginState, setQqLoginState] = useState('unknown');
  const [liveDisconnected, setLiveDisconnected] = useState(false);
  const [settings, setSettings] = useState<SettingItemView[]>([]);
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
  const setConfirmBusy = useCallback((busy: boolean) => {
    confirmBusyRef.current = busy;
    setConfirmBusyState(busy);
  }, []);
  const [dirtyEntry, setDirtyEntry] = useState<DirtyEntry | null>(null);
  const dirtyEntryRef = useRef<DirtyEntry | null>(null);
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

  useEffect(() => {
    pageRef.current = page;
  }, [page]);

  useEffect(() => {
    activeTabsRef.current = activeTabs;
  }, [activeTabs]);

  useLayoutEffect(() => {
    dirtyEntryRef.current = dirtyEntry;
  }, [dirtyEntry]);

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
    activeTabsRef.current = { ...activeTabsRef.current, [pageId]: tabId };
    setActiveTabs((prev) => ({ ...prev, [pageId]: tabId }));
  }, []);

  useLayoutEffect(() => {
    return subscribeSettingsRead((rows, writing) => {
      if (!writing || signingOutRef.current) return;
      setSettingsAvailable(rows !== null);
      if (!rows) return;
      // Keep the verified post-write snapshot even if the dashboard refresh fails.
      hadTimingBaseline.current = true;
      setSettings(rows);
    });
  }, []);

  const refreshLiveData = useCallback(async () => {
    if (signingOutRef.current) return;
    const seq = ++liveSeqRef.current;
    const generation = hasActiveScheduleWrites() ? null : getSettingsWriteGen();
    const qqEpoch = qqEventSeqRef.current;
    const results = await Promise.allSettled([
      fetchConsoleStatus(),
      fetchPendingItems(),
      fetchSettingsList(),
      fetchConversationStates(),
      fetchQqLoginState(),
      fetchReleaseStatus(),
    ]);
    const [statusRes, pendingRes, settingsRes, statesRes, qqRes, releasesRes] = results;

    if (seq !== liveSeqRef.current || signingOutRef.current) return;

    const hasUnauthorized = results.some(
      (res) =>
        res.status === 'rejected' &&
        res.reason instanceof ApiRequestError &&
        res.reason.status === 401,
    );
    const anyFulfilled = results.some((res) => res.status === 'fulfilled');

    if (hasUnauthorized) {
      consecutiveLiveFailuresRef.current = 0;
      setLiveDisconnected(false);
    } else if (anyFulfilled) {
      consecutiveLiveFailuresRef.current = 0;
      setLiveDisconnected(false);
    } else {
      consecutiveLiveFailuresRef.current += 1;
      if (consecutiveLiveFailuresRef.current >= 2) {
        setLiveDisconnected(true);
      }
    }

    let fallbackUpdate: string | null = null;
    if (statusRes.status === 'fulfilled') {
      const s = statusRes.value;
      const stopped = s.socialV2Paused === true || s.stopped === true || s.paused === true;
      setRunState(stopped ? '已暂停' : '运行中');
      if (typeof s.mode === 'string' && s.mode) {
        setGlobalMode(canonicalMode(s.mode));
      }
      if (typeof s.updateAvailable === 'string' && s.updateAvailable) {
        fallbackUpdate = s.updateAvailable;
      }
    }

    if (releasesRes.status === 'fulfilled') {
      const tag = releasesRes.value.available?.tag;
      setUpdateAvailable(typeof tag === 'string' && tag ? tag : fallbackUpdate);
    } else if (statusRes.status === 'fulfilled') {
      setUpdateAvailable(fallbackUpdate);
    }

    if (pendingRes.status === 'fulfilled') {
      const items = Array.isArray(pendingRes.value.pending)
        ? pendingRes.value.pending
        : pendingRes.value.items;
      setPendingCount(Array.isArray(items) ? items.length : 0);
    }

    if (generation === getSettingsWriteGen()) {
      const response = settingsRes.status === 'fulfilled' ? settingsRes.value : null;
      const rows = response?.settings;
      const checked = Boolean(response?.ok && !response.storeError && Array.isArray(rows));
      const complete = checked && Boolean(readTiming(rows ?? null));
      // A fallback value after a store error must never make a pending draft look saved.
      const usable = checked && (complete || !hadTimingBaseline.current);
      setSettingsAvailable(usable);
      setSettingsSearchPolicy(usable ? response?.searchPolicy ?? null : null);
      if (complete && response) {
        hadTimingBaseline.current = true;
        commitSharedSettingsRead(response, generation);
      } else {
        markSharedSettingsReadFailed(generation);
      }
      if (Array.isArray(rows) && (usable || !hadTimingBaseline.current)) setSettings(rows);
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
  }, []);

  const cancelRefresh = useCallback(() => {
    authSeqRef.current++;
    liveSeqRef.current++;
  }, []);

  const clearSession = useCallback(() => {
    hadTimingBaseline.current = false;
    setSettings([]);
    setSettingsAvailable(false);
    setSettingsSearchPolicy(null);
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
      if (!status.authenticated) liveSeqRef.current++;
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
    const timer = window.setInterval(() => {
      if (!document.hidden && !signingOutRef.current) {
        void refreshLiveData();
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
      opts?: { hasValidationErrors?: boolean; onSave?: () => Promise<void> | void },
    ) => {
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

  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.isComposing) return;
      const key = event.key.toLowerCase();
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
          void curDirty.onSave();
        }
      } else if (event.key === 'Escape') {
        if (paletteOpen) {
          setPaletteOpen(false);
        } else if (confirmRequest) {
          if (!confirmBusy) {
            if (!confirmBusyRef.current) {
        setConfirmRequest(null);
      }
          }
        } else if (inspector) {
          setInspector(null);
        } else if (navDrawerOpen) {
          setNavDrawerOpen(false);
        }
      }
    };
    window.addEventListener('keydown', onKeyDown);
    return () => window.removeEventListener('keydown', onKeyDown);
  }, [confirmBusy, confirmRequest, inspector, navDrawerOpen, paletteOpen, setInspector]);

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
      setPaletteOpen(false);
      navigate('settings', 'registry');
      setHighlightedKey(key);
      if (openDrawer) {
        setInspector({ kind: 'setting', key });
      }
      window.setTimeout(() => {
        setHighlightedKey((curr) => (curr === key ? null : curr));
      }, 2400);
    },
    [navigate, setInspector],
  );

  const saveSetting = useCallback(
    async (
      setting: string,
      value: unknown,
      confirm = false,
      expectedEndpoint?: string,
      expectedRevision?: string,
    ) => {
      const res = await saveSettingValue(setting, value, confirm, expectedEndpoint, expectedRevision);
      await refreshLiveData();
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
      const res = await resetSettingValue(setting, confirm, expectedRevision);
      await refreshLiveData();
      setSettingsMutationSeq((s) => s + 1);
      if (typeof res.wakeRefreshError === 'string' && res.wakeRefreshError) {
        pushToast(`已恢复默认设置 ${setting}（唤醒计划刷新失败：${res.wakeRefreshError}）`, 'warn');
      } else {
        pushToast(`已恢复默认设置 ${setting}`, 'success');
      }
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
        highlightedKey,
        jumpToSetting,
        runState,
        globalMode,
        pendingCount,
        updateAvailable,
        qqLoginState,
        triggerQqLoginWindow,
        settings,
        settingsAvailable,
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
        setDirtyEntry,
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
