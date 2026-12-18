import type { SettingItemView, SettingsSearchPolicy } from '../../api/client';
import type { DetailedModelRoute } from '../../api/config';
import { Callout } from '../../components/Primitives';
import { parseSettingDraftForSave } from '../../utils/herHelpers';
import { searchDraftKeys, searchPermissions } from '../../utils/searchPermissions';
import { validateSettingDraft } from '../../utils/settingValidation';

const previewKeys = ['harness.historyShare', 'harness.contextTokens', 'harness.routes', ...searchDraftKeys];
const number = new Intl.NumberFormat('zh-CN');

function settingsReader(settings: SettingItemView[], drafts: Record<string, unknown>) {
  return (key: string) => {
    const item = settings.find((entry) => entry.key === key);
    if (!item || item.redacted) return;
    const value = drafts[key] === undefined ? item.value : drafts[key];
    if (validateSettingDraft(item, value)) return;
    return parseSettingDraftForSave(item, value);
  };
}

function readBudget(read: ReturnType<typeof settingsReader>) {
  const share = read('harness.historyShare');
  const contexts = read('harness.contextTokens') as Record<string, number> | undefined;
  if (typeof share !== 'number' || !contexts) return null;

  // Match harness::budget: round the share before multiplying, then truncate whole tokens.
  const permille = Math.round(share * 1000);
  return (route: DetailedModelRoute) => {
    const configured = Object.hasOwn(contexts, route.id);
    const context = configured ? contexts[route.id] : 64_000;
    const output = route.maxOutputTokens ?? 4096;
    const input = route.maxInputTokens == null
      ? Math.max(0, context - output)
      : Math.min(context, route.maxInputTokens);
    return {
      window: number.format(context) + (configured ? '' : '（默认）'),
      threshold: number.format(Math.floor(context * permille / 1000)),
      recent: number.format(Math.floor(context * 150 / 1000)),
      input: number.format(input),
      output: number.format(output) + (route.maxOutputTokens == null ? '（默认）' : ''),
    };
  };
}

interface TurnBudgetPreviewProps {
  routes: DetailedModelRoute[] | null;
  implicit: boolean;
  settings: SettingItemView[];
  searchPolicy: SettingsSearchPolicy | null;
  drafts: Record<string, unknown>;
  dirtyKeys: string[];
}

export function TurnBudgetPreview({ routes, implicit, settings, searchPolicy, drafts, dirtyKeys }: TurnBudgetPreviewProps) {
  const currentSettings = settingsReader(settings, {});
  const current = readBudget(currentSettings);
  if (!routes?.length || !current) {
    return <Callout compact className="mb-3">路由或上下文设置尚未就绪，暂时无法预览。</Callout>;
  }

  const nextSettings = settingsReader(settings, drafts);
  const routesChanged = dirtyKeys.includes('harness.routes');
  const modelChanged = implicit && !routesChanged && dirtyKeys.includes('harness.model');
  const changed = modelChanged || previewKeys.some((key) => dirtyKeys.includes(key));
  const nextId = modelChanged ? nextSettings('harness.model') : null;
  const nextRoutes = routesChanged
    ? (nextSettings('harness.routes') as DetailedModelRoute[] | undefined)?.map(
      (route) => ({ ...route, model: route.model.trim() }),
    )
    : routes.map((route) => typeof nextId === 'string'
      ? { ...route, id: nextId.trim(), model: nextId.trim() }
      : route);
  const validSearchDraft = searchDraftKeys.every(
    (key) => !dirtyKeys.includes(key) || nextSettings(key) !== undefined,
  );
  const nextSearchPolicy = searchPolicy && {
    ...searchPolicy,
    mode: dirtyKeys.includes('webSearch.mode')
      ? nextSettings('webSearch.mode') as SettingsSearchPolicy['mode'] : searchPolicy.mode,
    automation: dirtyKeys.includes('webSearch.automation')
      ? nextSettings('webSearch.automation') as SettingsSearchPolicy['automation'] : searchPolicy.automation,
    provider: dirtyKeys.includes('webSearch.provider')
      ? nextSettings('webSearch.provider') as SettingsSearchPolicy['provider'] : searchPolicy.provider,
    providerOrder: dirtyKeys.includes('webSearch.providerOrder') ? 'explicit' as const : searchPolicy.providerOrder,
    explicitModel: searchPolicy.explicitModel || dirtyKeys.includes('webSearch.model'),
  };
  const draft = changed && nextRoutes && (!modelChanged || nextId) && validSearchDraft
    ? readBudget(nextSettings)
    : null;
  const rows = draft && routesChanged
    ? [...new Set([...routes.map(({ id }) => id), ...(nextRoutes ?? []).map(({ id }) => id)])]
    : routes.map(({ id }) => id);

  const display = (
    route: DetailedModelRoute | undefined,
    budget: NonNullable<ReturnType<typeof readBudget>>,
    policy: SettingsSearchPolicy | null,
  ) => {
    if (!route) return null;
    return {
      ...budget(route),
      protocol: route.protocol === 'responses' ? 'Responses' : 'Chat Completions',
      model: route.model,
      search: searchPermissions(route, policy),
    };
  };
  return (
    <div className="mb-3 space-y-2 rounded-md border border-hairline p-3 text-compact">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <h3 className="font-semibold text-fg">上下文软阈值</h3>
        <span className="text-fg-muted">对话回合 · 估算 Token</span>
      </div>
      <p className="text-fg-secondary">
        主路由和回退路由按各自窗口估算。检查点保留最近 15% 的完整轮次。输入空间还要扣除指令、工具、图片、当前消息和估算余量。每次输出仍有上限，回合时限由任务决定。
      </p>
      <p className="text-fg-secondary">
        Native 随模型请求授权检索，服务商可自行确定查询。Managed 由 HER 校验查询后发送。会话权限、任务和服务商限制还可进一步收紧。摘要、Digest 和其他无工具任务关闭检索。
      </p>
      {changed && !draft && (
        <Callout compact tone="warn">草稿无效，暂时只显示当前值。请修正下方标记的输入。</Callout>
      )}
      <div className="overflow-x-auto">
        <table aria-label="上下文软阈值" className="w-full border-collapse text-compact">
          <thead className="border-b border-hairline bg-subtle text-fg-muted">
            <tr>
              <th className="px-2 py-1 text-left font-medium">路由</th>
              <th className="px-2 py-1 text-right font-medium">上下文窗口</th>
              <th className="px-2 py-1 text-right font-medium">当前阈值</th>
              {draft && <th className="px-2 py-1 text-right font-medium">草稿阈值</th>}
              <th className="px-2 py-1 text-right font-medium">最近历史目标</th>
              <th className="px-2 py-1 text-right font-medium">输入上限 / 输出预留</th>
              <th className="px-2 py-1 text-left font-medium">协议 / 模型 / 检索</th>
            </tr>
          </thead>
          <tbody className="divide-y divide-hairline">
            {rows.map((id) => {
              const saved = routes.find((route) => route.id === id);
              const live = display(saved, current, searchPolicy);
              const idle = saved?.idlePolicy;
              const next = draft ? display(
                nextRoutes?.find((route) => route.id === (routesChanged ? id : nextId ?? id)),
                draft,
                nextSearchPolicy,
              ) : null;
              const values = (key: 'window' | 'recent' | 'input' | 'output') => (
                <>
                  {live?.[key] ?? '—'}
                  {next && next[key] !== live?.[key] && <span className="text-accent-fg"> → {next[key]}</span>}
                </>
              );
              const routeDetail = (view: NonNullable<typeof live>) => (
                <>
                  <span>{view.protocol} · {view.model} · {view.search.route}</span>
                  <span className="block text-fg-muted">
                    检索上限 · 互动 {view.search.interactive} · 自动 {view.search.automation}
                  </span>
                  {view.search.warning && <span className="block text-fg-muted">{view.search.warning}</span>}
                </>
              );
              return (
                <tr key={id} className="hover:bg-hover/60">
                  <th scope="row" className="break-all px-2 py-1 text-left font-mono font-medium">
                    {id}
                    {next && typeof nextId === 'string' && <span className="text-accent-fg"> → {nextId.trim()}</span>}
                  </th>
                  <td className="px-2 py-1 text-right tabular-nums">{values('window')}</td>
                  <td className="px-2 py-1 text-right tabular-nums">{live?.threshold ?? '—'}</td>
                  {draft && <td className="px-2 py-1 text-right tabular-nums text-accent-fg">{next?.threshold ?? '移除'}</td>}
                  <td className="px-2 py-1 text-right tabular-nums">{values('recent')}</td>
                  <td className="px-2 py-1 text-right tabular-nums">{values('input')} / {values('output')}</td>
                  <td className="break-all px-2 py-1 text-left">
                    {live && routeDetail(live)}
                    {idle && (
                      <span className="block text-fg-muted">
                        {idle.cacheTtlMinutes === null
                          ? '未设置缓存有效期，不按空闲时间触发。'
                          : `缓存有效期 ${idle.cacheTtlMinutes} 分钟，上次输入至少 ${number.format(idle.inputTokenCap)} 个词元时，最早在缓存到期前一分钟尝试整理。`}
                      </span>
                    )}
                    {next && (!live || next.protocol !== live.protocol || next.model !== live.model ||
                      next.search.route !== live.search.route || next.search.interactive !== live.search.interactive ||
                      next.search.automation !== live.search.automation || next.search.warning !== live.search.warning) && (
                      <div className="text-accent-fg">草稿 · {routeDetail(next)}</div>
                    )}
                  </td>
                </tr>
              );
            })}
          </tbody>
        </table>
      </div>
    </div>
  );
}
