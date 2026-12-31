import React, { useEffect, useId, useMemo, useRef, useState } from 'react';
import {
  CornerDownLeft,
  MessageSquare,
  Moon,
  RefreshCw,
  Search,
  SlidersHorizontal,
  Sparkles,
  Sun,
  X,
} from 'lucide-react';
import { NAV_ITEMS } from '../catalog/navigation';
import { useConsole } from '../stores/consoleStore';
import { groupLabel, hasSettingName, indexSettings, settingMatcher, type SettingSearchEntry } from '../utils/settingSearch';
import { IconButton, useDialogFocus } from './Primitives';

interface PaletteItem {
  id: string;
  category: '页面与标签页' | '实时设置项' | '会话' | '常用快捷操作';
  title: string;
  subtitle: string;
  searchBlob: string;
  setting?: SettingSearchEntry;
  onSelect: () => void;
}


export const CommandPalette: React.FC = () => {
  const { paletteOpen } = useConsole();
  if (!paletteOpen) return null;
  return <CommandPaletteDialog />;
};

const CommandPaletteDialog: React.FC = () => {
  const {
    setPaletteOpen,
    navigate,
    settings,
    settingsAvailable,
    authLoading,
    authStatus,
    refreshAuthAndShell,
    jumpToSetting,
    conversations,
    setInspector,
    theme,
    toggleTheme,
    refreshLiveData,
    pushToast,
  } = useConsole();

  const [query, setQuery] = useState('');
  const composing = useRef(false);
  const panel = useDialogFocus(true, composing);
  const optionRefs = useRef<Record<string, HTMLButtonElement | null>>({});
  const baseId = useId();
  const listboxId = `${baseId}-listbox`;

  const index = useMemo(() => settingsAvailable ? indexSettings(settings) : [], [settings, settingsAvailable]);

  const allItems = useMemo<PaletteItem[]>(() => {
    const pages: PaletteItem[] = [];
    for (const nav of NAV_ITEMS) {
      pages.push({
        id: `nav-${nav.id}`,
        category: '页面与标签页',
        title: nav.label,
        subtitle: `${nav.groupLabel} · ${nav.path}`,
        searchBlob: `${nav.label} ${nav.shortLabel} ${nav.pinyin} ${nav.path} ${nav.description}`.toLowerCase(),
        onSelect: () => navigate(nav.id),
      });
      for (const tab of nav.tabs ?? []) {
        pages.push({
          id: `tab-${nav.id}-${tab.id}`,
          category: '页面与标签页',
          title: `${nav.label} › ${tab.label}`,
          subtitle: `${nav.groupLabel} · 标签页`,
          searchBlob: `${nav.label} ${tab.label} ${nav.pinyin} ${tab.pinyin}`.toLowerCase(),
          onSelect: () => navigate(nav.id, tab.id),
        });
      }
    }

    const settingItems: PaletteItem[] = index.map((entry) => ({
      id: `set-${entry.item.key}`,
      category: '实时设置项',
      title: entry.item.label,
      subtitle: `${groupLabel(entry.item.group)} · ${entry.item.key}${hasSettingName(entry.item.key) ? '' : ' · 待翻译'}`,
      searchBlob: entry.searchBlob,
      setting: entry,
      onSelect: () => jumpToSetting(entry.item.key, true),
    }));

    const convItems: PaletteItem[] = conversations.map((c) => ({
      id: `conv-${c.key}`,
      category: '会话',
      title: c.name || c.key,
      subtitle: `${c.key}${c.phase ? ` · ${c.phase}` : ''}`,
      searchBlob: `${c.name ?? ''} ${c.key} ${c.phase ?? ''} hh`.toLowerCase(),
      onSelect: () => {
        navigate('conversations');
        setInspector({ kind: 'conversation', id: c.key });
      },
    }));

    const quickItems: PaletteItem[] = [
      {
        id: 'act-theme',
        category: '常用快捷操作',
        title: theme === 'light' ? '切换到深色模式' : '切换到浅色模式',
        subtitle: '界面显示偏好',
        searchBlob: '深色 浅色 主题 theme dark light ssms',
        onSelect: toggleTheme,
      },
      {
        id: 'act-refresh',
        category: '常用快捷操作',
        title: '立即刷新运行状态',
        subtitle: '拉取最新心跳、待处理队列与设置列表',
        searchBlob: '刷新 状态 refresh sx',
        onSelect: () => {
          if (authStatus?.authenticated) void refreshLiveData();
          else void refreshAuthAndShell();
          pushToast('正在刷新运行状态', 'info');
        },
      },
    ];

    return [...pages, ...convItems, ...settingItems, ...quickItems];
  }, [
    conversations,
    jumpToSetting,
    navigate,
    pushToast,
    authStatus,
    refreshAuthAndShell,
    refreshLiveData,
    setInspector,
    index,
    theme,
    toggleTheme,
  ]);

  function resultsFor(text: string): PaletteItem[] {
    const q = text.trim().toLowerCase();
    if (!q) return allItems.slice(0, 14);
    const tokens = q.split(/\s+/);
    const matches = settingMatcher(index, q);
    const items = allItems.filter((item) =>
      item.setting ? matches(item.setting) : tokens.every((token) => item.searchBlob.includes(token)),
    );
    const exact = items.findIndex(item => item.setting?.item.key.toLowerCase() === q);
    if (exact > 0) items.unshift(...items.splice(exact, 1));
    return items;
  }

  // Capture even the initial selection. A refresh may move or remove it.
  const [activeId, setActiveId] = useState<string | undefined>(() => allItems[0]?.id);
  const filtered = resultsFor(query);
  const activeIndex = filtered.findIndex(item => item.id === activeId);
  const activeItem = filtered[activeIndex];
  const activeOptionId = activeItem ? `${baseId}-opt-${activeItem.id}` : undefined;

  useEffect(() => {
    if (!activeItem) return;
    optionRefs.current[activeItem.id]?.scrollIntoView?.({ block: 'nearest' });
  }, [activeItem, activeIndex]);

  const groups = new Map<PaletteItem['category'], PaletteItem[]>();
  for (const item of filtered) {
    const group = groups.get(item.category);
    if (group) group.push(item);
    else groups.set(item.category, [item]);
  }
  const grouped = Array.from(groups, ([category, items]) => ({ category, items }));

  const runItem = (item: PaletteItem) => {
    setPaletteOpen(false);
    item.onSelect();
  };

  return (
    <div
      className="fixed inset-0 z-palette flex items-start justify-center px-3 pt-[min(12dvh,6rem)] pb-3 sm:px-4"
      role="dialog"
      aria-modal="true"
      aria-label="全局命令搜索"
      ref={panel}
    >
      <button
        type="button"
        tabIndex={-1}
        aria-label="关闭全局命令搜索"
        onClick={() => setPaletteOpen(false)}
        className="absolute inset-0 bg-scrim"
      />
      <div className="relative flex max-h-full w-full max-w-xl flex-col overflow-hidden rounded-xl border border-strong bg-overlay shadow-overlay">
        <div className="flex shrink-0 items-center gap-2 border-b border-hairline px-3 py-2.5">
          <Search className="h-4 w-4 shrink-0 text-fg-muted" />
          <input
            type="text"
            role="combobox"
            aria-expanded={grouped.length > 0}
            aria-controls={listboxId}
            aria-autocomplete="list"
            aria-activedescendant={activeOptionId}
            aria-label="全局命令搜索"
            value={query}
            onCompositionStart={() => { composing.current = true; }}
            onCompositionEnd={() => { composing.current = false; }}
            onBlur={() => { composing.current = false; }}
            onChange={(e) => {
              const next = e.target.value;
              setQuery(next);
              setActiveId(resultsFor(next)[0]?.id);
            }}
            onKeyDown={(e) => {
              if (composing.current || e.nativeEvent.isComposing || e.keyCode === 229) return;
              if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
                e.preventDefault();
                if (!filtered.length) return;
                const delta = e.key === 'ArrowDown' ? 1 : -1;
                const next = activeIndex < 0
                  ? (delta > 0 ? 0 : filtered.length - 1)
                  : (activeIndex + delta + filtered.length) % filtered.length;
                setActiveId(filtered[next].id);
              } else if (e.key === 'Enter') {
                e.preventDefault();
                if (activeItem) runItem(activeItem);
              }
            }}
            placeholder="搜索页面、设置或会话…"
            className="h-7 min-w-0 flex-1 rounded-sm bg-transparent px-1.5 text-body text-fg placeholder:text-fg-muted"
          />
          <IconButton
            size="sm"
            variant="ghost"
            label="关闭命令面板"
            onClick={() => setPaletteOpen(false)}
            className="text-fg-muted hover:text-fg"
          >
            <X className="h-4 w-4" />
          </IconButton>
        </div>

        <div
          id={listboxId}
          role="listbox"
          aria-label="搜索结果"
          hidden={grouped.length === 0}
          className="min-h-0 max-h-[400px] overflow-y-auto overscroll-contain p-2"
        >
          {grouped.map((g, gIdx) => {
            const groupLabelId = `${baseId}-cat-${gIdx}`;
            return (
              <div key={g.category} role="group" aria-labelledby={groupLabelId} className="mb-2 last:mb-0">
                <div
                  id={groupLabelId}
                  role="presentation"
                  className="px-2.5 py-1 text-micro font-semibold text-fg-muted"
                >
                  {g.category}
                </div>
                {g.items.map((item) => {
                  const isActive = item === activeItem;
                  return (
                    <button
                      key={item.id}
                      id={`${baseId}-opt-${item.id}`}
                      ref={(el) => {
                        optionRefs.current[item.id] = el;
                      }}
                      type="button"
                      role="option"
                      tabIndex={-1}
                      data-setting-key={item.setting?.item.key}
                      aria-selected={isActive}
                      onMouseMove={() => setActiveId(item.id)}
                      onClick={() => runItem(item)}
                      className={`flex w-full items-center justify-between gap-3 rounded-lg px-2.5 py-2 text-left transition-[color,background-color,border-color] ${
                        isActive ? 'bg-accent-soft text-accent-fg' : 'hover:bg-subtle'
                      }`}
                    >
                      <div className="flex min-w-0 items-center gap-2.5">
                        <span className={isActive ? 'text-accent-fg' : 'text-fg-muted'}>
                          {item.category === '会话' ? (
                            <MessageSquare className="h-3.5 w-3.5" />
                          ) : item.category === '实时设置项' ? (
                            <SlidersHorizontal className="h-3.5 w-3.5" />
                          ) : item.category === '常用快捷操作' ? (
                            item.id === 'act-theme' ? (
                              theme === 'light' ? (
                                <Moon className="h-3.5 w-3.5" />
                              ) : (
                                <Sun className="h-3.5 w-3.5" />
                              )
                            ) : (
                              <RefreshCw className="h-3.5 w-3.5" />
                            )
                          ) : (
                            <Sparkles className="h-3.5 w-3.5" />
                          )}
                        </span>
                        <div className="min-w-0">
                          <div className="truncate text-body font-medium text-fg">
                            {item.title}
                          </div>
                          <div className="truncate font-mono text-micro text-fg-muted">
                            {item.subtitle}
                          </div>
                        </div>
                      </div>
                      {isActive && <CornerDownLeft className="h-3.5 w-3.5 shrink-0 opacity-70" />}
                    </button>
                  );
                })}
              </div>
            );
          })}
        </div>

        {!settingsAvailable && (
          <p role="status" className="px-4 py-2 text-compact text-fg-muted">
            {authLoading ? '正在读取设置…' : '设置读取失败，暂时无法搜索设置。'}
          </p>
        )}
        {settingsAvailable && grouped.length === 0 && (
          <div role="status" className="overflow-y-auto px-4 py-8 text-center text-compact text-fg-muted">
            没有找到匹配的页面、设置项或会话。试试输入 <code>hh</code>、<code>bf</code> 或{' '}
            <code>sendVoice</code>。
          </div>
        )}

        <div className="flex shrink-0 flex-wrap items-center justify-between gap-x-3 gap-y-1 border-t border-hairline bg-subtle/70 px-3.5 py-2 text-micro text-fg-muted">
          <span>↑↓ 选择 · Enter 跳转 · Esc 关闭</span>
          <span>支持中文、拼音首字母、完整键名</span>
        </div>
      </div>
    </div>
  );
};
