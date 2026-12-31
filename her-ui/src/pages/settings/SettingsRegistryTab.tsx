import React, { useEffect, useMemo, useRef, useState } from 'react';
import { SlidersHorizontal } from 'lucide-react';
import { SettingItemView } from '../../api/client';
import { EmptyState, SearchInput } from '../../components/ConsoleWidgets';
import { Badge, Button, Card, CardHeader, Select, SettingField, Switch } from '../../components/Primitives';
import { useConsole } from '../../stores/consoleStore';
import { formatAppliesLabel } from '../../utils/format';
import { focusSettingEditor } from '../../utils/settingFocus';
import { settingValuesEqual, useSettingsDrafts } from '../../utils/herHelpers';
import { groupLabel, indexSettings, settingMatcher } from '../../utils/settingSearch';

function isSettingNonDefault(item: SettingItemView): boolean {
  if (item.kind.type === 'password' || item.kind.type === 'password list') {
    return Boolean(item.isSet || item.boundElsewhere);
  }
  return !settingValuesEqual(item.value, item.default);
}

export const SettingsRegistryTab: React.FC = () => {
  const { settings, settingsAvailable, authLoading, settingJump, setInspector } = useConsole();

  const [search, setSearch] = useState('');
  const [selectedGroup, setSelectedGroup] = useState<string>('all');
  const [nonDefaultOnly, setNonDefaultOnly] = useState(false);

  const rowRefs = useRef<Record<string, HTMLDivElement | null>>({});

  const index = useMemo(() => indexSettings(settings), [settings]);
  const localizedSettings = useMemo(() => index.map(({ item }) => item), [index]);

  const editableSettings = useMemo(
    () => localizedSettings.filter((item) => item.managedBy !== 'consoleAuth'),
    [localizedSettings],
  );

  const { drafts, setDraft, handleReset } = useSettingsDrafts(editableSettings, '全局设置', { checkLiveBaseline: true });

  const nonDefaultCount = useMemo(
    () => localizedSettings.filter(isSettingNonDefault).length,
    [localizedSettings],
  );

  const groupCounts = useMemo(() => {
    const counts = new Map<string, number>();
    for (const item of localizedSettings) {
      counts.set(item.group, (counts.get(item.group) ?? 0) + 1);
    }
    return Array.from(counts.entries());
  }, [localizedSettings]);

  const [seenJump, setSeenJump] = useState<typeof settingJump>(null);
  const [announcement, setAnnouncement] = useState('');
  if (settingJump !== seenJump) {
    setSeenJump(settingJump);
    const entry = settingJump && index.find(({ item }) => item.key === settingJump.key);
    if (entry) {
      const cleared: string[] = [];
      if (!settingMatcher(index, search)(entry)) {
        setSearch('');
        cleared.push('搜索');
      }
      if (selectedGroup !== 'all' && selectedGroup !== entry.item.group) {
        setSelectedGroup('all');
        cleared.push('分组');
      }
      if (nonDefaultOnly && !isSettingNonDefault(entry.item)) {
        setNonDefaultOnly(false);
        cleared.push('仅看非默认值');
      }
      setAnnouncement(`已定位到「${entry.item.label}」${cleared.length ? `，已清除筛选：${cleared.join('、')}` : ''}`);
    }
  }

  const revealed = useRef<typeof settingJump>(null);
  useEffect(() => {
    if (!settingJump || revealed.current === settingJump) return;
    const row = rowRefs.current[settingJump.key];
    const item = settings.find(item => item.key === settingJump.key);
    if (!row || !item) return;
    revealed.current = settingJump;
    if (!settingJump.openDrawer) focusSettingEditor(row, item);
    row.scrollIntoView?.({ block: 'center' });
  }, [settingJump, settings]);

  const filteredSettings = useMemo(() => {
    const matches = settingMatcher(index, search);
    return index.filter((entry) =>
      (selectedGroup === 'all' || entry.item.group === selectedGroup)
      && (!nonDefaultOnly || isSettingNonDefault(entry.item))
      && matches(entry),
    ).map(({ item }) => item);
  }, [index, selectedGroup, nonDefaultOnly, search]);

  const groupedSections = useMemo(() => {
    const map = new Map<string, SettingItemView[]>();
    for (const item of filteredSettings) {
      const list = map.get(item.group);
      if (list) {
        list.push(item);
      } else {
        map.set(item.group, [item]);
      }
    }
    return Array.from(map.entries());
  }, [filteredSettings]);

  const clearFilters = () => {
    setSearch('');
    setSelectedGroup('all');
    setNonDefaultOnly(false);
  };

  if (!settingsAvailable && settings.length === 0) {
    return authLoading ? <p role="status">正在读取设置…</p> : (
      <EmptyState
        icon={<SlidersHorizontal className="h-5 w-5" />}
        title="设置读取失败"
        description="暂时无法检索设置，请刷新后重试。"
      />
    );
  }

  return (
    <fieldset className="min-w-0 space-y-4" disabled={!settingsAvailable}>
      {!settingsAvailable && <p role="alert">设置读取失败。仅显示上次确认的设置和草稿，请刷新后再编辑。</p>}
      <div role="status" className="sr-only" aria-atomic="true">
        {settingJump && <span key={settingJump.id}>{announcement}</span>}
      </div>
      <div className="flex flex-wrap items-center gap-2.5">
        <div className="min-w-[220px] flex-1">
          <SearchInput
            value={search}
            onChange={setSearch}
            placeholder="搜索设置键名、标签、说明或分组…"
          />
        </div>

        <Select
          aria-label="按设置分组筛选"
          value={selectedGroup}
          onChange={(e) => setSelectedGroup(e.target.value)}
          className="w-auto max-w-full shrink-0"
        >
          <option value="all">全部分组（{localizedSettings.length} 项）</option>
          {groupCounts.map(([group, count]) => (
            <option key={group} value={group}>
              {groupLabel(group)} · {count}
            </option>
          ))}
        </Select>

        <div className="flex items-center gap-2 text-compact text-fg-secondary">
          <Switch
            checked={nonDefaultOnly}
            onChange={setNonDefaultOnly}
            label="仅看非默认值"
          />
          <span>仅看非默认 ({nonDefaultCount})</span>
        </div>

        {(search || selectedGroup !== 'all' || nonDefaultOnly) && (
          <Button size="sm" variant="ghost" onClick={clearFilters}>
            清空筛选
          </Button>
        )}
      </div>

      {settingsAvailable && groupedSections.length === 0 ? (
        <EmptyState
          icon={<SlidersHorizontal className="h-5 w-5" />}
          title="没有匹配的设置项"
          description="尝试清空搜索条件或切换「仅看非默认值」筛选。"
          action={
            <Button size="sm" variant="secondary" onClick={clearFilters}>
              显示全部设置
            </Button>
          }
        />
      ) : (
        groupedSections.map(([group, items]) => (
          <Card key={group}>
            <CardHeader
              title={groupLabel(group)}
              actions={<Badge tone={group === 'security' ? 'warn' : 'neutral'}>{items.length} 项</Badge>}
            />
            <div className="grid gap-x-6 gap-y-5 p-4 md:grid-cols-2">
              {items.map((item, idx) => {
                const isModified = isSettingNonDefault(item);
                const isHighlighted = settingJump?.key === item.key;
                const readOnly = item.managedBy === 'consoleAuth';
                const dividerClass =
                  idx === 0
                    ? ''
                    : idx === 1
                      ? 'max-md:border-t max-md:border-hairline max-md:pt-3'
                      : 'border-t border-hairline pt-3';
                return (
                  <div
                    key={item.key}
                    ref={(el) => {
                      rowRefs.current[item.key] = el;
                    }}
                    data-setting-key={item.key}
                    tabIndex={-1}
                    aria-label={item.label}
                    className={`min-w-0 ${
                      isHighlighted
                        ? 'row-flash -mx-2 rounded-md p-2 ring-2 ring-accent-fg'
                        : dividerClass
                    }`}
                  >
                    <div className="mb-2 flex flex-wrap items-center justify-between gap-2">
                      <div className="flex flex-wrap items-center gap-1.5">
                        {item.confirm ? (
                          <Badge tone="warn">{formatAppliesLabel(item.applies)}</Badge>
                        ) : (
                          <span className="text-micro text-fg-muted">{formatAppliesLabel(item.applies)}</span>
                        )}
                        {item.confirm && <Badge tone="warn">需确认</Badge>}
                        {isModified && <Badge tone="accent">非默认</Badge>}
                        {item.overriddenBy?.source && (
                          <Badge tone="warn">覆盖: {item.overriddenBy.source}</Badge>
                        )}
                        {readOnly && <Badge tone="neutral">只读（控制台鉴权托管）</Badge>}
                      </div>
                      <button
                        type="button"
                        onClick={() => setInspector({ kind: 'setting', key: item.key })}
                        className="text-micro font-medium text-accent-fg hover:underline"
                      >
                        详情抽屉
                      </button>
                    </div>

                    <SettingField
                      setting={item}
                      draftValue={drafts[item.key]}
                      onDraftChange={
                        readOnly ? undefined : (next) => setDraft(item.key, next)
                      }
                      onReset={readOnly ? undefined : () => handleReset(item.key)}
                    />
                  </div>
                );
              })}
            </div>
          </Card>
        ))
      )}
    </fieldset>
  );
};
