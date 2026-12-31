import React from 'react';
import {
  ArrowUpCircle,
  Bell,
  LogOut,
  Menu,
  Moon,
  PanelRightOpen,
  Search,
  Sun,
  X,
} from 'lucide-react';
import { NAV_GROUPS, NAV_ITEMS } from '../catalog/navigation';
import { useConsole } from '../stores/consoleStore';
import { NavIcon } from '../components/NavIcons';
import { ErrorBoundary } from '../components/ErrorBoundary';
import { InspectorDrawer } from '../components/InspectorDrawer';
import { Badge, IconButton, QqLoginBar, ReconnectBanner, useDialogFocus } from '../components/Primitives';

export const WorkbenchLayout: React.FC<{ children: React.ReactNode }> = ({ children }) => {
  const {
    page,
    navigate,
    navDrawerOpen,
    setNavDrawerOpen,
    setPaletteOpen,
    runState,
    globalMode,
    pendingCount,
    pendingLoading,
    updateAvailable,
    theme,
    toggleTheme,
    inspector,
    setInspector,
    conversations,
    signOut,
  } = useConsole();

  const firstConversationId = conversations[0]?.key ?? 'private:owner';
  const menuTrigger = React.useRef<HTMLButtonElement>(null);
  const menuPanel = useDialogFocus(navDrawerOpen);

  React.useEffect(() => {
    if (!navDrawerOpen) return;
    const trigger = menuTrigger.current;
    const closeOnDesktop = () => {
      if (!trigger?.getClientRects().length) setNavDrawerOpen(false);
    };
    window.addEventListener('resize', closeOnDesktop);
    return () => window.removeEventListener('resize', closeOnDesktop);
  }, [navDrawerOpen, setNavDrawerOpen]);

  const sidebarContent = (
    <div className="flex h-full flex-col bg-surface">
      <div className="flex h-10 shrink-0 items-center justify-between border-b border-hairline px-4">
        <span className="text-body font-bold tracking-tight text-fg">
          HER · 工作台
        </span>
        <IconButton
          size="sm"
          variant="ghost"
          label="关闭菜单"
          onClick={() => setNavDrawerOpen(false)}
          className="lg:hidden"
        >
          <X className="h-4 w-4" />
        </IconButton>
      </div>

      <nav className="flex-1 space-y-2 overflow-y-auto px-2 py-2" aria-label="主导航">
        {NAV_GROUPS.map((group) => {
          const items = NAV_ITEMS.filter((n) => n.groupId === group.id);
          return (
            <div key={group.id}>
              <div className="px-2 pb-0.5 text-micro font-semibold tracking-wider text-fg-muted">
                {group.label}
              </div>
              {items.map((item) => {
                const active = page === item.id;
                return (
                  <button
                    key={item.id}
                    type="button"
                    aria-current={active ? 'page' : undefined}
                    onClick={() => navigate(item.id)}
                    className={`flex w-full items-center gap-2 rounded-md border border-transparent px-2 py-1.5 text-compact transition-[color,background-color,border-color] ${
                      active
                        ? 'bg-accent-soft font-semibold text-accent-fg'
                        : 'text-fg-secondary hover:bg-hover hover:text-fg'
                    }`}
                  >
                    <NavIcon id={item.id} className="h-3.5 w-3.5 shrink-0" />
                    <span className="truncate">{item.shortLabel}</span>
                  </button>
                );
              })}
            </div>
          );
        })}
      </nav>
    </div>
  );

  return (
    <div className="flex h-dvh w-full overflow-hidden bg-canvas">
      <aside className="hidden w-[184px] shrink-0 border-r border-hairline lg:block">
        {sidebarContent}
      </aside>

      {navDrawerOpen && (
        <div
          role="dialog"
          aria-modal="true"
          aria-label="主导航"
          className="fixed inset-0 z-nav flex lg:hidden"
          ref={menuPanel}
        >
          <div className="relative w-[210px] border-r border-hairline bg-overlay shadow-overlay">
            {sidebarContent}
          </div>
          <button
            type="button"
            tabIndex={-1}
            aria-label="关闭菜单"
            className="flex-1 bg-scrim"
            onClick={() => setNavDrawerOpen(false)}
          />
        </div>
      )}

      <div className="flex min-w-0 flex-1 flex-col">
        <ReconnectBanner />
        <QqLoginBar />

        <header className="flex min-h-10 shrink-0 flex-wrap items-center justify-between gap-x-2 gap-y-1 border-b border-hairline bg-surface px-2 py-1 sm:px-6">
          <div className="flex min-w-16 flex-1 items-center gap-1.5 sm:gap-2 lg:min-w-7">
            <IconButton
              ref={menuTrigger}
              size="sm"
              variant="secondary"
              label="打开菜单"
              aria-haspopup="dialog"
              aria-expanded={navDrawerOpen}
              onClick={() => setNavDrawerOpen(true)}
              className="lg:hidden"
            >
              <Menu className="h-4 w-4" />
            </IconButton>
            <button
              type="button"
              aria-label="命令与检索… Ctrl+K"
              aria-keyshortcuts="Control+k Meta+k"
              aria-haspopup="dialog"
              title="命令与检索 (Ctrl+K)"
              onClick={() => setPaletteOpen(true)}
              className="@container flex h-7 min-w-7 max-w-72 flex-1 items-center rounded-md border border-strong bg-subtle/70 text-compact text-fg-muted shadow-control transition-[color,background-color,border-color] hover:border-accent-fg hover:text-fg"
            >
              <span className="flex w-full items-center justify-center gap-1.5 @min-[7.5rem]:justify-start @min-[7.5rem]:px-2.5">
                <Search className="h-3.5 w-3.5 shrink-0" />
                <span className="hidden @min-[7.5rem]:inline">命令与检索…</span>
                <kbd className="ml-auto hidden rounded-sm border border-hairline bg-surface px-1 font-mono text-micro @min-[11rem]:inline">Ctrl+K</kbd>
              </span>
            </button>
          </div>

          <div className="ml-auto flex min-w-0 flex-wrap items-center justify-end gap-1 sm:gap-1.5">
            <Badge tone={runState === '运行中' ? 'success' : 'warn'}>{runState}</Badge>
            <span className="hidden min-w-0 sm:flex">
              <Badge tone="neutral"><span className="max-w-32 truncate" title={globalMode}>{globalMode}</span></Badge>
            </span>
            {!pendingLoading && pendingCount !== 0 && (
              <button
                type="button"
                aria-label={pendingCount === null ? '待处理队列总数未知' : `待处理 ${pendingCount} 项`}
                onClick={() => navigate('overview')}
                className="inline-flex h-7 items-center gap-1 rounded-md border border-warn-border bg-warn-soft px-1.5 text-compact font-medium text-warn-fg hover:border-warn-fg"
              >
                <Bell className="h-3 w-3" />
                <span>{pendingCount ?? '?'}</span>
              </button>
            )}
            {updateAvailable && (
              <button
                type="button"
                aria-label="有更新"
                title="有更新"
                onClick={() => navigate('system', 'updates')}
                className="inline-flex h-7 min-w-7 items-center justify-center gap-1 rounded-md border border-accent-border bg-accent-soft px-1.5 text-compact font-medium text-accent-fg hover:border-accent-fg md:px-2"
              >
                <ArrowUpCircle className="h-3 w-3" />
                <span className="hidden md:inline">有更新</span>
              </button>
            )}
            <button
              type="button"
              onClick={() =>
                setInspector(inspector ? null : { kind: 'conversation', id: firstConversationId })
              }
              aria-label="检视抽屉"
              aria-expanded={inspector !== null}
              title="打开/关闭右侧详情抽屉"
              className={`inline-flex h-7 min-w-7 items-center justify-center gap-1 rounded-md border px-1.5 text-compact transition-[color,background-color,border-color] md:px-2 ${
                inspector
                  ? 'border-accent-border bg-accent-soft text-accent-fg'
                  : 'border-strong bg-surface text-fg-secondary shadow-control hover:bg-hover hover:text-fg'
              }`}
            >
              <PanelRightOpen className="h-3.5 w-3.5" />
              <span className="hidden md:inline">检视抽屉</span>
            </button>
            <IconButton
              size="sm"
              variant="ghost"
              label={theme === 'light' ? '切换到深色模式' : '切换到浅色模式'}
              onClick={toggleTheme}
            >
              {theme === 'light' ? (
                <Moon className="h-3.5 w-3.5" />
              ) : (
                <Sun className="h-3.5 w-3.5" />
              )}
            </IconButton>
            <IconButton
              size="sm"
              variant="ghost"
              label="退出登录"
              onClick={() => void signOut()}
            >
              <LogOut className="h-3.5 w-3.5" />
            </IconButton>
          </div>
        </header>

        <main className="flex-1 overflow-y-auto px-4 py-4 pb-20 sm:px-6">
          <div className="mx-auto max-w-6xl">
            <ErrorBoundary
              scope="page"
              resetKey={page}
              onGoOverview={() => navigate('overview')}
            >
              {children}
            </ErrorBoundary>
          </div>
        </main>
      </div>

      <InspectorDrawer />
    </div>
  );
};
