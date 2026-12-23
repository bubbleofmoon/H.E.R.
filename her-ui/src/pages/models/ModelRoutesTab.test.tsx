import React from 'react';
import { act, fireEvent, render, screen, within } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { markSessionChanged } from '../../api/client';
import type { SettingItemView, SettingsSearchPolicy } from '../../api/client';
import { ConfirmModal, StickySaveBar, ToastHost } from '../../components/Primitives';
import { ConsoleProvider } from '../../stores/consoleStore';
import { ModelRoutesTab } from './ModelRoutesTab';

const searchPolicyDefaults: SettingsSearchPolicy = {
  mode: 'route', automation: 'off', provider: 'auto', providerOrder: 'default',
  explicitModel: false, endpointRestricted: false, maxUsesConfigured: false,
};

describe('ModelRoutesTab context thresholds', () => {
  afterEach(() => {
    vi.unstubAllGlobals();
  });

  async function renderRoutes({
    implicit = false,
    storeError = false,
    policy = false,
    noReceipts = false,
    searchPolicy = searchPolicyDefaults,
    routes: routeFixture = null as { id: string; model: string }[] | null,
    modelsRoutes = null as { id: string; model: string }[] | null,
    modelsGate = null as Promise<void> | null,
    onModelsRequest = null as (() => void) | null,
    modelsStoreError = null as string | null,
    modelsOk = true,
    modelsReject = false,
    chainState = (storeError || modelsStoreError ? 'unavailable' : 'ready') as 'ready' | 'missing-model' | 'invalid-list' | 'unavailable',
    decisionState = (storeError || modelsStoreError ? 'unavailable' : 'off') as 'off' | 'matched' | 'missing' | 'unavailable',
    decisionRouteIndex = null as number | null,
    firstRouteIndex = (storeError || modelsStoreError ? null : 0) as number | null,
  } = {}) {
    window.history.replaceState(null, '', '/models');
    const routes = routeFixture ?? (implicit
      ? [{ id: 'primary', model: 'primary' }]
      : [{ id: 'primary', model: 'a' }, { id: 'backup', model: 'b' }]);
    const settings: SettingItemView[] = [
      { key: 'harness.model', value: 'primary', kind: { type: 'model id', maxChars: 200 } },
      { key: 'harness.historyShare', value: 0.82, default: 0.82, kind: { type: 'number', min: 0.1, max: 0.95 } },
      { key: 'harness.contextTokens', value: { primary: 1_000_000 }, default: {}, kind: { type: 'route tokens', min: 1000, max: 10_000_000 } },
      { key: 'harness.routes', value: implicit ? null : routes, editRevision: 'fixture-revision-one', kind: { type: 'route list' } },
    ].map((item) => ({ ...item, group: 'model and cost', applies: 'live', label: item.key, hint: '' }));
    settings.push(
      { key: 'webSearch.mode', value: searchPolicy.mode, kind: { type: 'choice', options: ['route', 'managed', 'off'] }, group: 'model and cost', applies: 'live', label: '互动检索', hint: '' },
      { key: 'webSearch.automation', value: searchPolicy.automation, kind: { type: 'choice', options: ['route', 'managed', 'off'] }, group: 'model and cost', applies: 'live', label: '自动检索', hint: '' },      { key: 'webSearch.provider', value: searchPolicy.provider, kind: { type: 'choice', options: ['auto', 'tavily', 'responses'] }, group: 'model and cost', applies: 'live', label: '检索服务商', hint: '' },
      { key: 'webSearch.model', value: 'default-model', kind: { type: 'model id', maxChars: 200 }, group: 'model and cost', applies: 'live', label: '检索模型', hint: '' },
      { key: 'webSearch.providerOrder', value: ['deepseek', 'bing'], kind: { type: 'ordered list', options: ['deepseek', 'tavily', 'bing'] }, group: 'model and cost', applies: 'live', label: '检索顺序', hint: '' },
    );
    if (policy) {
      settings.push(...[
        { key: 'memory.enabled', value: true, kind: { type: 'switch' } },
        { key: 'memory.autoFlush.enabled', value: false, kind: { type: 'switch' } },
        { key: 'memory.learning.mode', value: 'scheduled', kind: { type: 'choice' } },
        { key: 'memory.digest.time', value: '03:00', kind: { type: 'daily time' } },
        { key: 'harness.summaries', value: true, kind: { type: 'switch' } },
        { key: 'harness.preparation.enabled', value: true, kind: { type: 'switch' } },
        { key: 'harness.maxSteps', value: 8, label: '旧的步数', kind: { type: 'integer' } },
        { key: 'harness.maxTokens', value: 65536, label: '旧的 Token 限额', kind: { type: 'integer' } },
      ].map((item) => ({
        group: item.key.startsWith('memory.') ? 'memory and digest' : 'model and cost',
        applies: 'live', label: item.key, hint: '', ...item,
        kind: { ...item.kind, ...(item.key === 'memory.learning.mode' ? { options: ['disabled', 'scheduled', 'shared'] } : {}) },
      })));
    }
    const writes: string[] = [];
    vi.stubGlobal('fetch', vi.fn<typeof fetch>(async (input, init) => {
      const url = String(input);
      if (init?.method === 'POST') writes.push(url);
      if (url === '/api/auth/status') return Response.json({ ok: true, passwordSet: true, authenticated: true, authKind: 'browser' });
      if (url === '/api/settings') return Response.json({ ok: true, settings: settings.map(item => ({ ...item, scope: 'global', ...(!storeError && ['harness.routes', 'harness.model', 'harness.decision.route'].includes(item.key) ? { routeRevision: 'a'.repeat(64) } : {}) })), searchPolicy, storeError: storeError ? 'unavailable' : null });
      if (url === '/api/settings/models') {
        onModelsRequest?.();
        if (modelsGate) await modelsGate;
        if (modelsReject) throw new Error('models unavailable');
        return Response.json({
          ok: modelsOk,
          ...(modelsStoreError ? { storeError: modelsStoreError } : {}),
          routes: (modelsRoutes ?? routes).map((route, idx) => ({
            ...route,
            idlePolicy: idx === 0
              ? { cacheTtlMinutes: 2.5, inputTokenCap: 4200 }
              : { cacheTtlMinutes: null, inputTokenCap: 5300 },
          })),
          conversations: [],
          chainState,
          decisionState,
          decisionRouteIndex,
          firstRouteIndex,
          turnLimits: { chatSeconds: 120, chatSource: 'file', mimicHardCapMs: 420_000, mimicCeilingMs: 1_800_000 },
          workCoverage: noReceipts ? {
            digest: null, pendingPackets: null, joint: null, sharing: 'eligible', lastPreparation: null,
          } : {
            digest: { originals: 14, replies: 4, gaps: 2 },
            pendingPackets: 1,
            sharing: 'scheduledOnly',
            lastPreparation: 'digestBudget',
            joint: { submitted: 3, withoutVerifiedDigest: 1 },
          },
        });
      }
      if (url === '/api/schedule/tasks') return Response.json({
        ok: true, desired: { state: 'running', wants: { live: true, console: true, jobs: true } },
        tasks: [{ id: 'memory-digest', enabled: false, running: false }, { id: 'memory-digest-check', enabled: true, running: false }],
      });
      return Response.json({ ok: true });
    }));
    await act(async () => {
      render(<ConsoleProvider><ModelRoutesTab /><StickySaveBar /><ConfirmModal /><ToastHost /></ConsoleProvider>);
    });

    return writes;
  }

  it('displays each saved route’s idle policy separately from window pressure', async () => {
    await renderRoutes();
    const table = screen.getByRole('table', { name: '上下文软阈值' });
    expect(within(table).getByRole('row', { name: /primary/ })).toHaveTextContent(
      /缓存有效期 2.5 分钟.*上次输入至少 4,200/,
    );
    expect(within(table).getByRole('row', { name: /backup/ })).toHaveTextContent(
      /未设置缓存有效期.*不按空闲时间触发/,
    );
  });

  it('shows saved deadlines and separates verified work, gaps and pending receipts', async () => {
    const writes = await renderRoutes({ policy: true });
    expect(screen.getByText(/普通聊天和管理员模式.*120 秒.*配置文件/)).toBeInTheDocument();
    expect(screen.getByText(/模拟模式.*420 秒.*1,800 秒/)).toBeInTheDocument();
    expect(screen.getByText(/已核验原文 14.*回复 4.*缺口 2/)).toBeInTheDocument();
    expect(screen.getByText(/待确认结果 1/)).toBeInTheDocument();
    expect(screen.getByText(/最近一次准备.*Digest 预算不足/)).toBeInTheDocument();
    expect(screen.getByText(/合并请求 3.*未核验.*1/)).toBeInTheDocument();
    expect(screen.getByText(/仅由计划 Digest 发起/)).toBeInTheDocument();
    expect(writes).toEqual([]);
  });

  it('keeps absent receipts distinct from a verified zero without displaying prior results', async () => {
    await renderRoutes({ implicit: true, noReceipts: true });
    expect(screen.getByText(/暂无可核验的 Digest 覆盖记录/)).toBeInTheDocument();
    expect(screen.getByText(/待确认结果 未知/)).toBeInTheDocument();
    expect(screen.getByText(/最近一次准备.*暂无已核验结果/)).toBeInTheDocument();
    expect(screen.queryByText(/合并请求 0/)).toBeNull();
    expect(screen.queryByText(/已核验原文 0/)).toBeNull();
  });

  it('previews per-route context and valid drafts without writing settings', async () => {
    const writes = await renderRoutes();
    const table = within(screen.getByRole('table', { name: '上下文软阈值' }));
    const primary = table.getByRole('row', { name: /primary/ });
    expect(primary).toHaveTextContent('820,000');
    const fallback = table.getByRole('row', { name: /backup/ });
    expect(fallback).toHaveTextContent(/64,000.*默认.*52,480/);
    expect(screen.getByText(/每次输出.*上限.*回合时限/)).toBeInTheDocument();
    expect(screen.queryByLabelText('单回合 Token 预算上限')).toBeNull();
    expect(screen.queryByLabelText('单回合最大模型请求步数')).toBeNull();
    fireEvent.change(screen.getByLabelText('历史预算比例'), { target: { value: '0.8125' } });
    expect(primary).toHaveTextContent(/820,000.*813,000/);
    expect(fallback).toHaveTextContent(/52,480.*52,032/);
    const windows = screen.getByLabelText('路由上下文窗口');
    fireEvent.change(windows, { target: { value: '{"primary":1001}' } });
    expect(within(primary).getByText('813')).toBeInTheDocument();
    fireEvent.change(windows, { target: { value: '{"primary":999}' } });
    expect(screen.getByText(/草稿无效/)).toBeInTheDocument();
    expect(primary).toHaveTextContent('820,000');
    expect(within(primary).queryByText('813')).toBeNull();
    expect(screen.getByRole('button', { name: '保存' })).toBeDisabled();
    expect(writes).toEqual([]);
  });

  it('previews a route protocol and search draft and blocks an incompatible save', async () => {
    const writes = await renderRoutes();
    const editor = screen.getByRole('textbox', { name: '模型路由链（harness.routes）' });
    const draft = (protocol: string) => JSON.stringify([
      { id: 'primary', model: 'a', protocol, search: 'native', maxOutputTokens: 2048 },
      { id: 'backup', model: 'b', search: 'off' },
    ]);
    fireEvent.change(editor, { target: { value: draft('responses') } });
    const table = within(screen.getByRole('table', { name: '上下文软阈值' }));
    expect(table.getByRole('row', { name: /primary/ })).toHaveTextContent(/Responses.*Native/);
    expect(table.getByRole('row', { name: /backup/ })).toHaveTextContent('Off');
    expect(screen.getByText(/服务商可自行确定查询/)).toBeInTheDocument();
    fireEvent.change(editor, { target: { value: draft('chat_completions') } });
    expect(editor).toHaveAttribute('aria-invalid', 'true');
    expect(screen.getByRole('button', { name: '保存' })).toBeDisabled();
    expect(writes).toEqual([]);
  });

  it.each([
    { providerOrder: 'explicit' }, { provider: 'tavily' },
    { endpointRestricted: true }, { maxUsesConfigured: true },
  ] as const)('caps a Native route draft at Managed for saved search restrictions %o', async (restrictions) => {
    const writes = await renderRoutes({
      searchPolicy: { ...searchPolicyDefaults, ...restrictions, automation: 'route' },
    });
    fireEvent.change(screen.getByRole('textbox', { name: '模型路由链（harness.routes）' }), {
      target: { value: JSON.stringify([{ id: 'primary', model: 'a', protocol: 'responses', search: 'native' }]) },
    });
    const table = within(screen.getByRole('table', { name: '上下文软阈值' }));
    const row = within(table.getByRole('row', { name: /primary/ }));
    expect(row.getByText(/草稿/)).toHaveTextContent(/Native.*互动 Managed.*自动 Managed/);
    expect(row.getByText(/本地检索设置要求 Managed/)).toBeInTheDocument();
    expect(writes).toEqual([]);
  });

  it('previews provider order and unsupported provider drafts without writing', async () => {
    const writes = await renderRoutes();
    fireEvent.change(screen.getByRole('textbox', { name: '模型路由链（harness.routes）' }), {
      target: { value: JSON.stringify([{ id: 'primary', model: 'a', protocol: 'responses', search: 'native' }]) },
    });
    const table = within(screen.getByRole('table', { name: '上下文软阈值' }));
    const row = within(table.getByRole('row', { name: /primary/ }));
    const draft = () => row.getByText(/草稿/);
    expect(draft()).toHaveTextContent(/互动 Native.*自动 Off/);
    fireEvent.click(screen.getByRole('button', { name: '上移 bing' }));
    expect(draft()).toHaveTextContent(/互动 Managed.*自动 Off/);
    const provider = screen.getByRole('combobox', { name: '检索服务商' });
    fireEvent.change(provider, { target: { value: 'responses' } });
    expect(draft()).toHaveTextContent(/互动 不可用.*自动 不可用.*显式设置检索模型/);
    fireEvent.change(screen.getByRole('textbox', { name: '网页检索辅助模型' }), {
      target: { value: 'checked-query-model' },
    });
    expect(draft()).toHaveTextContent(/互动 Managed.*自动 Off/);
    fireEvent.change(screen.getByRole('combobox', { name: '互动检索权限' }), { target: { value: 'off' } });
    expect(draft()).toHaveTextContent(/互动 Off.*自动 Off/);
    expect(writes).toEqual([]);
  });

  it.each([
    [{ provider: 'responses', maxUsesConfigured: true, explicitModel: true }, /无法执行检索次数上限/],
    [{ providerOrder: 'invalid' }, /通道优先级无效/],
    [{ provider: null }, /服务商不受支持/],
    [{ automation: null }, /检索权限设置无效/],
  ] as const)('reports unsupported search configuration %o as unavailable', async (restrictions, reason) => {
    await renderRoutes({ searchPolicy: { ...searchPolicyDefaults, ...restrictions } });
    const table = within(screen.getByRole('table', { name: '上下文软阈值' }));
    const row = table.getByRole('row', { name: /primary/ });
    expect(row).toHaveTextContent(/互动 不可用.*自动 不可用/);
    expect(row).toHaveTextContent(reason);
  });

  it('shows separate work controls and withholds retired limits from the editor', async () => {
    await renderRoutes({ policy: true });
    expect(screen.getByLabelText('自动回忆')).toBeChecked();
    expect(screen.getByLabelText('计划 Digest 开关')).not.toBeChecked();
    expect(screen.getByLabelText('长期记忆提取')).toHaveValue('scheduled');
    expect(screen.getByLabelText('历史摘要')).toBeChecked();
    expect(screen.getByLabelText('后台检查点准备')).toBeChecked();
    expect(screen.getByLabelText('每日 Digest 时间')).toHaveValue('03:00');
    expect(await screen.findByText('每日 Digest 已暂停')).toBeInTheDocument();
    expect(screen.queryByLabelText('旧的步数')).toBeNull();
    expect(screen.queryByLabelText('旧的 Token 限额')).toBeNull();
  });

  it('shows the decision call as off without marking a route', async () => {
    await renderRoutes({ decisionState: 'off', decisionRouteIndex: null, firstRouteIndex: 0 });

    expect(screen.getByText(/决策调用已关闭/)).toBeInTheDocument();
    for (const label of ['#1 · primary', '#2 · backup']) {
      const row = screen.getByText(label).parentElement!;
      expect(within(row).queryByText('决策路由')).not.toBeInTheDocument();
    }
    expect(screen.queryByText(/已保存的决策路由不在当前列表中/)).not.toBeInTheDocument();
  });

  it('matches the authoritative decision row when masked displayed ids collide', async () => {
    await renderRoutes({
      routes: [
        { id: '[REDACTED]', model: 'masked-a' },
        { id: '[REDACTED]', model: 'masked-b' },
      ],
      decisionState: 'matched',
      decisionRouteIndex: 1,
      firstRouteIndex: 0,
    });

    const firstRow = screen.getByText('#1 · [REDACTED]').parentElement!;
    const secondRow = screen.getByText('#2 · [REDACTED]').parentElement!;
    expect(within(firstRow).getByText('当前首选')).toBeInTheDocument();
    expect(within(firstRow).queryByText('决策路由')).not.toBeInTheDocument();
    expect(within(secondRow).getByText('决策路由')).toBeInTheDocument();
  });

  it('warns when the saved decision route is missing and explains restore or disable', async () => {
    await renderRoutes({
      chainState: 'ready',
      decisionState: 'missing',
      decisionRouteIndex: null,
      firstRouteIndex: 0,
    });

    const warning = screen.getByText(/已保存的决策路由不在当前列表中/);
    expect(warning).toHaveTextContent(/恢复/);
    expect(warning).toHaveTextContent(/关闭|禁用|停用/);
    for (const label of ['#1 · primary', '#2 · backup']) {
      const row = screen.getByText(label).parentElement!;
      expect(within(row).queryByText('决策路由')).not.toBeInTheDocument();
    }
    expect(screen.queryByText(/决策调用已关闭/)).not.toBeInTheDocument();
  });

  it.each([
    ['store error', { modelsStoreError: 'unavailable', chainState: 'unavailable' as const, firstRouteIndex: null }],
    ['unavailable chain state', { chainState: 'unavailable' as const, firstRouteIndex: null }],
    ['negative ok', { modelsOk: false }],
    ['transport error', { modelsReject: true }],
  ] as const)('blocks route writes for %s', async (_name, overrides) => {
    await renderRoutes(overrides);
    expect(await screen.findByRole('textbox', { name: '模型路由链（harness.routes）' })).toBeDisabled();
    expect(screen.getByLabelText('默认会话模型（harness.model）')).toBeDisabled();
  });

  it.each(['invalid-list', 'missing-model'] as const)('allows route repair for %s', async (chainState) => {
    await renderRoutes({
      chainState,
      decisionState: chainState === 'invalid-list' ? 'unavailable' : 'off',
      decisionRouteIndex: null,
      firstRouteIndex: null,
    });
    expect(await screen.findByRole('textbox', { name: '模型路由链（harness.routes）' })).toBeEnabled();
  });

  it('shows the decision route as unverifiable when the settings store is unavailable', async () => {
    await renderRoutes({ storeError: true });

    expect(screen.getByText(/决策路由暂不可核实/)).toBeInTheDocument();
    expect(screen.queryByText(/已保存的决策路由不在当前列表中/)).not.toBeInTheDocument();
    for (const label of ['#1 · primary', '#2 · backup']) {
      const row = screen.getByText(label).parentElement!;
      expect(within(row).queryByText('决策路由')).not.toBeInTheDocument();
    }
  });

  it('treats an invalid route list as unverifiable', async () => {
    await renderRoutes({
      chainState: 'invalid-list',
      decisionState: 'unavailable',
      decisionRouteIndex: null,
      firstRouteIndex: null,
    });

    expect(screen.getByText(/决策路由暂不可核实/)).toBeInTheDocument();
    expect(screen.queryByText(/已保存的决策路由不在当前列表中/)).not.toBeInTheDocument();
  });

  it('explains an absent conversation model separately from an invalid list', async () => {
    await renderRoutes({
      modelsRoutes: [], chainState: 'missing-model', decisionState: 'missing', firstRouteIndex: null,
    });
    expect(screen.getByText(/尚未配置普通对话模型/)).toBeInTheDocument();
    expect(screen.getByText(/已保存的决策路由不在当前列表中/)).toBeInTheDocument();
    expect(screen.queryByText(/模型路由列表无效/)).not.toBeInTheDocument();
  });

  it('ignores a late models response after the session changes', async () => {
    let startModels!: () => void;
    let releaseModels!: () => void;
    const modelsStarted = new Promise<void>((resolve) => { startModels = resolve; });
    const modelsGate = new Promise<void>((resolve) => { releaseModels = resolve; });
    await renderRoutes({
      modelsGate,
      modelsRoutes: [{ id: 'late', model: 'late-stale-model' }],
      onModelsRequest: startModels,
    });

    await act(async () => { await modelsStarted; });
    act(() => { markSessionChanged(); });
    await act(async () => {
      releaseModels();
      await modelsGate;
    });

    expect(screen.queryByText(/late-stale-model/)).not.toBeInTheDocument();
  });

  it('keeps the route draft when another tab has changed the stored routes', async () => {
    const writes = await renderRoutes();
    const editor = screen.getByRole('textbox', { name: '模型路由链（harness.routes）' });
    const draft = '[{"id":"primary","model":"mine","protocol":"responses"}]';
    fireEvent.change(editor, { target: { value: draft } });

    const backend = vi.mocked(fetch).getMockImplementation();
    vi.mocked(fetch).mockImplementation(async (input, init) => {
      const endpoint = String(input);
      if (endpoint === '/api/settings/routes/preview') {
        return Response.json({
          ok: true, routeRevision: 'a'.repeat(64), proposalRevision: 'd'.repeat(64),
          beforeCount: 2, afterCount: 1, repairInvalidList: false, losesLastModel: false,
          decisionEffect: 'unchanged', decisionMissing: false,
        });
      }
      const response = await backend!(input, init);
      if (endpoint !== '/api/settings') return response;
      const result = await response.json();
      const routeItem = result.settings.find((item: SettingItemView) => item.key === 'harness.routes');
      routeItem.value = [{ id: 'primary', model: 'other-tab' }];
      routeItem.editRevision = 'fixture-revision-two';
      for (const item of result.settings) if (item.routeRevision) item.routeRevision = 'b'.repeat(64);
      return Response.json(result);
    });

    await act(async () => { fireEvent.click(screen.getByRole('button', { name: '保存' })); });
    expect(await screen.findByText(/设置已在别处更改/)).toBeInTheDocument();
    expect(editor).toHaveValue(draft);
    expect(writes).toEqual([]);
  });

  it.each(['save', 'reset'])('keeps a draft when another tab wins after the read during %s', async (action) => {
    await renderRoutes();
    const draft = '[{"id":"primary","model":"mine","protocol":"responses"}]';
    const editor = screen.getByRole('textbox', { name: '模型路由链（harness.routes）' });
    fireEvent.change(editor, { target: { value: draft } });
    const backend = vi.mocked(fetch).getMockImplementation();
    const received: { expectedRevision?: string; settings?: Record<string, unknown>; confirm?: boolean; proposalRevision?: string }[] = [];
    const expected = action === 'reset' ? 'b'.repeat(64) : 'a'.repeat(64);
    vi.mocked(fetch).mockImplementation(async (input, init) => {
      const endpoint = String(input);
      if (!endpoint.startsWith('/api/settings/') || init?.method !== 'POST') return backend!(input, init);
      if (endpoint === '/api/settings/routes/reset-preview') return Response.json({
        ok: true, setting: 'harness.routes', routeRevision: expected,
        beforeCount: 2, afterCount: 1, losesLastModel: false, repairInvalidList: false, decisionEffect: 'unchanged',
      });
      if (endpoint === '/api/settings/routes/preview') return Response.json({
        ok: true, routeRevision: expected, proposalRevision: 'd'.repeat(64),
        beforeCount: 2, afterCount: 1, repairInvalidList: false, losesLastModel: false,
        decisionEffect: 'unchanged', decisionMissing: false,
      });
      const write = JSON.parse(String(init?.body ?? '{}'));
      received.push(write);
      // Another tab commits immediately after this tab's last successful read.
      return write.expectedRevision === expected
        ? Response.json({ ok: false, code: 'settingsRevisionConflict', error: 'setting revision changed; refresh and review your draft' }, { status: 409 })
        : Response.json({ ok: true, value: null });
    });

    if (action === 'reset') {
      const field = screen.getByRole('group', { name: '路由链设置项' });
      fireEvent.click(within(field).getByRole('button', { name: '恢复默认' }));
      await screen.findByRole('dialog');
      await act(async () => {
        fireEvent.click(within(screen.getByRole('dialog')).getByRole('button', { name: '确认恢复' }));
      });
      expect(await within(screen.getByRole('dialog')).findByRole('alert')).toHaveTextContent(/草稿已保留/);
    } else {
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: '保存' })); });
      expect(await screen.findByText(/草稿已保留/)).toBeInTheDocument();
      expect(Object.keys(received[0]?.settings ?? {})).toEqual(['harness.routes']);
      expect(received[0]?.settings?.['harness.routes']).toEqual([
        expect.objectContaining({ id: 'primary', model: 'mine', protocol: 'responses' }),
      ]);
      expect(received[0]?.confirm).toBe(true);
      expect(received[0]?.proposalRevision).toBe('d'.repeat(64));
    }
    expect(received).toHaveLength(1);
    expect(received[0]?.expectedRevision).toBe(expected);
    expect(editor).toHaveValue(draft);
  });

  it('saves edited route fields through one grouped proposal', async () => {
    await renderRoutes();
    const draft = [
      { id: 'primary', model: 'a', protocol: 'responses' },
      { id: 'backup', model: 'b' },
    ];
    fireEvent.change(screen.getByRole('textbox', { name: '模型路由链（harness.routes）' }), {
      target: { value: JSON.stringify(draft) },
    });
    const backend = vi.mocked(fetch).getMockImplementation();
    const previews: { settings?: Record<string, unknown>; expectedRevision?: string }[] = [];
    const applies: { settings?: Record<string, unknown>; expectedRevision?: string; confirm?: boolean; proposalRevision?: string }[] = [];
    vi.mocked(fetch).mockImplementation(async (input, init) => {
      const endpoint = String(input);
      if (endpoint === '/api/settings/routes/preview') {
        previews.push(JSON.parse(String(init?.body ?? '{}')));
        return Response.json({
          ok: true, routeRevision: 'a'.repeat(64), proposalRevision: 'd'.repeat(64),
          beforeCount: 2, afterCount: 2, repairInvalidList: false, losesLastModel: false,
          decisionEffect: 'unchanged', decisionMissing: false,
        });
      }
      if (endpoint === '/api/settings/routes/apply') {
        applies.push(JSON.parse(String(init?.body ?? '{}')));
        return Response.json({
          ok: true, proposalRevision: 'd'.repeat(64),
          applied: [{ setting: 'harness.routes', changed: true, revision: 2 }],
        });
      }
      return backend!(input, init);
    });
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: '保存' })); });
    await vi.waitFor(() => expect(applies).toHaveLength(1));
    expect(previews).toHaveLength(1);
    expect(Object.keys(previews[0]?.settings ?? {})).toEqual(['harness.routes']);
    expect(previews[0]?.expectedRevision).toBe('a'.repeat(64));
    expect(applies[0]?.expectedRevision).toBe('a'.repeat(64));
    expect(applies[0]?.confirm).toBe(true);
    expect(applies[0]?.proposalRevision).toBe('d'.repeat(64));
    expect(Object.keys(applies[0]?.settings ?? {})).toEqual(['harness.routes']);
    expect(applies[0]?.settings?.['harness.routes']).toEqual([
      expect.objectContaining({ id: 'primary', model: 'a', protocol: 'responses' }),
      expect.objectContaining({ id: 'backup', model: 'b' }),
    ]);
  });

  it('uses the model ID for an implicit route, including an unsaved model change', async () => {
    await renderRoutes({ implicit: true });
    const table = screen.getByRole('table', { name: '上下文软阈值' });
    fireEvent.change(screen.getByLabelText('默认会话模型（harness.model）'), { target: { value: 'other' } });
    expect(table).toHaveTextContent(/primary.*other.*64,000.*默认.*820,000.*52,480/);
  });

  it('does not advertise defaults when the settings store is unavailable', async () => {
    await renderRoutes({ storeError: true });
    expect(screen.queryByText(/已核验原文 14/)).toBeNull();
    expect(screen.queryByText(/普通聊天和管理员模式.*120 秒/)).toBeNull();
    expect(screen.queryByRole('table', { name: '上下文软阈值' })).toBeNull();
    expect(screen.getByText(/暂时无法预览/)).toBeInTheDocument();
  });

  const reorderPrimary = { id: 'primary', model: 'a', reasoningEffort: 'high', maxOutputTokens: 32000, maxInputTokens: 64000, protocol: 'responses', retry429: true, pool: 'spare', search: 'native' };
  const reorderBackup = { id: 'backup', model: 'b', reasoningEffort: null, maxOutputTokens: null, retry429: false };
  const reorderRoutes = [reorderPrimary, reorderBackup];
  const reorderMismatch = [{ ...reorderPrimary, model: 'other' }, reorderBackup];

  function stubReorderWrites(
    overrides: { preview?: Record<string, unknown>; apply?: Record<string, unknown> } = {},
  ) {
    const backend = vi.mocked(fetch).getMockImplementation();
    const previews: { settings?: Record<string, unknown>; expectedRevision?: string }[] = [];
    const applies: { settings?: Record<string, unknown>; expectedRevision?: string; confirm?: boolean; proposalRevision?: string }[] = [];
    vi.stubGlobal('fetch', vi.fn<typeof fetch>(async (input, init) => {
      const url = String(input);
      const body = JSON.parse(String(init?.body ?? '{}'));
      if (url === '/api/settings/routes/preview') {
        previews.push(body);
        const payload = {
          ok: true, routeRevision: 'a'.repeat(64), proposalRevision: 'd'.repeat(64),
          beforeCount: 2, afterCount: 2, repairInvalidList: false, losesLastModel: false,
          decisionEffect: 'unchanged', decisionMissing: false, ...overrides.preview,
        };
        return Response.json(payload, payload.ok === false ? { status: 409 } : undefined);
      }
      if (url === '/api/settings/routes/apply') {
        applies.push(body);
        const payload = {
          ok: true, proposalRevision: 'd'.repeat(64),
          applied: [{ setting: 'harness.routes', changed: true, revision: 2 }],
          ...overrides.apply,
        };
        return Response.json(payload, payload.ok === false ? { status: 409 } : undefined);
      }
      return backend!(input, init);
    }));
    return { previews, applies };
  }

  function expectReordered(
    previews: { settings?: Record<string, unknown>; expectedRevision?: string }[],
    applies: { settings?: Record<string, unknown>; expectedRevision?: string; confirm?: boolean; proposalRevision?: string }[],
    routes: unknown,
    applyCount = 1,
  ) {
    expect(previews).toHaveLength(1);
    expect(previews[0]?.settings).toEqual({ 'harness.routes': routes });
    expect(previews[0]?.expectedRevision).toBe('a'.repeat(64));
    expect(applies).toHaveLength(applyCount);
    if (!applyCount) return;
    expect(applies[0]?.settings).toEqual({ 'harness.routes': routes });
    expect(applies[0]?.expectedRevision).toBe('a'.repeat(64));
    expect(applies[0]?.confirm).toBe(true);
    expect(applies[0]?.proposalRevision).toBe('d'.repeat(64));
  }

  it('uses IconButton tooltips for route reordering and applies the exact swapped list', async () => {
    await renderRoutes({ routes: reorderRoutes });
    const { previews, applies } = stubReorderWrites();
    const moveDownPrimary = screen.getByRole('button', { name: '下移 primary' });
    const moveUpBackup = screen.getByRole('button', { name: '上移 backup' });
    expect(moveDownPrimary).toHaveAttribute('title', '下移 primary');
    expect(moveUpBackup).toHaveAttribute('title', '上移 backup');
    await act(async () => {
      fireEvent.click(moveDownPrimary);
    });
    await vi.waitFor(() => expectReordered(previews, applies, [reorderBackup, reorderPrimary]));
  });
  it.each(['preview', 'apply'] as const)('refuses stale reorder at %s without replay', async (phase) => {
    await renderRoutes({ routes: reorderRoutes });
    const { previews, applies } = stubReorderWrites({
      [phase]: { ok: false, code: 'settingsRevisionConflict', error: 'stale' },
    });
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: '下移 primary' })); });
    await screen.findByText(/设置已在别处更改/);
    expectReordered(previews, applies, [reorderBackup, reorderPrimary], phase === 'apply' ? 1 : 0);
  });

  it.each([
    { name: 'masked', setup: { routes: [reorderPrimary, { ...reorderBackup, model: '[REDACTED]' }] } },
    { name: 'mismatched', setup: { modelsRoutes: reorderMismatch } },
    { name: 'implicit', setup: { implicit: true } },
  ])('withholds reorder for $name route data', async ({ setup }) => {
    const writes = await renderRoutes({ routes: reorderRoutes, ...setup });
    expect(screen.queryByRole('button', { name: '下移 primary' })).not.toBeInTheDocument();
    expect(writes).toEqual([]);
  });
});

describe('ModelRoutesTab secret setting labels and inline validation', () => {
  beforeEach(() => {
    window.history.replaceState(null, '', '/models');
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  it('associates <label htmlFor> with secret inputs, shows inline role="alert", and disables Save buttons while invalid', async () => {
    const savedCalls: Array<{ setting: string; value: unknown }> = [];
    vi.stubGlobal(
      'fetch',
      vi.fn<typeof fetch>(async (input, init) => {
        const url = typeof input === 'string' ? input : input.toString();
        let payload: Record<string, unknown> = { ok: true };
        if (url === '/api/auth/status') {
          payload = { ok: true, passwordSet: true, authenticated: true, authKind: 'browser' };
        } else if (url === '/api/settings') {
          payload = {
            ok: true,
            settings: [
              {
                scope: 'global', key: 'harness.apiBaseUrl',
                label: '模型接口地址',
                hint: '接口地址',
                group: 'model and cost',
                applies: 'live',
                value: 'https://api.example.com/v1',
                kind: { type: 'model endpoint', maxChars: 2048 },
              },
              {
                scope: 'global', key: 'harness.apiKey',
                label: '对话模型接口 API 密钥',
                hint: '仅写凭据',
                group: 'endpoint credentials',
                applies: 'live',
                isSet: false,
                kind: { type: 'password' },
              },
              {
                scope: 'global', key: 'webSearch.apiKeys.tavily',
                label: 'Tavily 检索密钥池',
                hint: '密钥池',
                group: 'endpoint credentials',
                applies: 'live',
                isSet: false,
                kind: { type: 'password list', minItems: 1, maxItems: 32, minBytes: 8, maxBytes: 4096 },
              },
            ],
          };
        } else if (url === '/api/settings/models') {
          payload = {
            ok: true,
            chainState: 'missing-model', decisionState: 'off',
            routes: [],
            conversations: [],
            effectiveModelEndpoint: 'https://api.example.com/v1',
            effectiveModelEndpointSource: 'settings',
          };
        } else if (url === '/api/settings/set') {
          savedCalls.push(JSON.parse(String(init?.body ?? '{}')) as { setting: string; value: unknown });
          payload = { ok: true };
        } else if (url === '/api/socialV2/states') {
          payload = { ok: true, conversations: [] };
        } else if (url === '/api/pending') {
          payload = { ok: true, pending: [] };
        } else if (url === '/api/qq/login') {
          payload = { ok: true, state: 'ready' };
        }
        return new Response(JSON.stringify(payload), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        });
      }),
    );

    await act(async () => {
      render(
        <ConsoleProvider>
          <ModelRoutesTab />
          <StickySaveBar />
        </ConsoleProvider>,
      );
    });

    const secretInput = await screen.findByLabelText('对话模型接口 API 密钥（harness.apiKey）');
    expect(screen.queryByText('webSearch.apiKeys.tavily')).toBeNull();
    expect(secretInput.tagName).toBe('INPUT');
    expect(secretInput.id).toBeTruthy();

    await act(async () => {
      fireEvent.change(secretInput, { target: { value: 'short' } });
    });

    expect(secretInput).toHaveAttribute('aria-invalid', 'true');
    const describedBy = secretInput.getAttribute('aria-describedby');
    expect(describedBy).toBeTruthy();
    const alert = document.getElementById(describedBy!);
    expect(alert).toHaveAttribute('role', 'alert');
    expect(screen.getByRole('button', { name: '保存密钥' })).toBeDisabled();
    expect(screen.getByRole('button', { name: '保存' })).toBeDisabled();

    await act(async () => {
      window.dispatchEvent(
        new KeyboardEvent('keydown', { key: 's', ctrlKey: true, cancelable: true, bubbles: true }),
      );
    });
    expect(savedCalls).toEqual([]);

    await act(async () => {
      fireEvent.change(secretInput, { target: { value: 'sk-valid-secret-1234' } });
    });

    expect(secretInput).not.toHaveAttribute('aria-invalid');
    expect(document.getElementById(describedBy!)).toBeNull();
    expect(screen.getByRole('button', { name: '保存密钥' })).toBeEnabled();
    expect(screen.getByRole('button', { name: '保存' })).toBeEnabled();
  });

  it('clears a refreshed credential only against the revision that opened the draft', async () => {
    let revision = 'a'.repeat(64);
    const original = revision;
    const writes: Record<string, unknown>[] = [];
    vi.stubGlobal('fetch', vi.fn<typeof fetch>(async (input, init) => {
      const path = String(input);
      if (path === '/api/auth/status') return Response.json({ ok: true, authenticated: true, authKind: 'browser' });
      if (path === '/api/settings') return Response.json({ ok: true, settings: [
        { scope: 'global', key: 'harness.apiKey', label: 'Key', hint: '', kind: { type: 'password' }, editRevision: revision,
          isSet: revision === original, boundElsewhere: revision !== original, applies: 'live', group: 'endpoint credentials' },
      ] });
      if (path === '/api/settings/models') return Response.json({ ok: true, routes: [], conversations: [] });
      if (path === '/api/settings/reset' && init?.method === 'POST') {
        const body = JSON.parse(String(init.body));
        writes.push(body);
        if (body.expectedRevision !== revision) {
          return Response.json({ ok: false, code: 'settingsRevisionConflict', error: 'changed' }, { status: 409 });
        }
      }
      return Response.json({ ok: true });
    }));
    await act(async () => render(<ConsoleProvider><ModelRoutesTab /><ConfirmModal /><ToastHost /></ConsoleProvider>));
    const key = await screen.findByLabelText('对话模型接口 API 密钥（harness.apiKey）');
    fireEvent.change(key, { target: { value: 'test-draft-value' } });
    revision = 'b'.repeat(64);
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: '刷新路由' })); });
    expect(await screen.findByText('端点已变更，需重新输入')).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: '清空凭据' }));
    await act(async () => {
      fireEvent.click(within(screen.getByRole('dialog')).getByRole('button', { name: '确认清空' }));
    });
    expect(writes).toEqual([{ setting: 'harness.apiKey', expectedRevision: original }]);
    expect(await screen.findByText(/草稿已保留/)).toBeInTheDocument();
    expect(key).toHaveValue('test-draft-value');
  });

  it.each([
    { reset: false, afterEndpoint: false },
    { reset: true, afterEndpoint: false },
    { reset: false, afterEndpoint: true },
  ])('guards endpoint changes made while saving a model key %o', async ({ reset, afterEndpoint }) => {
    const revision = 'a'.repeat(64);
    const endpoint = 'https://api.example.com/v1';
    const replacement = 'https://other.example.com/v1';
    let currentEndpoint = endpoint;
    const writes: Record<string, unknown>[] = [];
    const expectedPath = reset ? '/api/settings/reset' : '/api/settings/set';
    vi.stubGlobal('fetch', vi.fn<typeof fetch>(async (input, init) => {
      const path = String(input);
      if (path === '/api/auth/status') return Response.json({ ok: true, passwordSet: true, authenticated: true, authKind: 'browser' });
      if (path === '/api/settings') return Response.json({ ok: true, settings: [
        { scope: 'global', key: 'harness.apiBaseUrl', value: currentEndpoint, editRevision: revision, group: 'model and cost',
          fallback: { source: 'dependencies.json', value: 'https://default.example.com/v1' },
          label: 'Endpoint', hint: '', applies: 'live', kind: { type: 'model endpoint' } },
        { scope: 'global', key: 'harness.apiKey', isSet: true, group: 'endpoint credentials',
          label: 'Key', hint: '', applies: 'live', kind: { type: 'password' } },
      ] });
      if (path === '/api/settings/models') return Response.json({
        ok: true, routes: [], conversations: [], effectiveModelEndpoint: currentEndpoint, effectiveModelEndpointSource: 'settings',
      });
      if (init?.method === 'POST') {
        const body = JSON.parse(String(init.body));
        writes.push({ path, ...body });
        if (body.setting === 'harness.apiBaseUrl' && body.expectedRevision === revision) {
          if (!afterEndpoint) {
            return Response.json({ ok: false, code: 'settingsRevisionConflict', error: 'changed elsewhere' }, { status: 409 });
          }
          // The endpoint edit commits, then another writer installs a different endpoint.
          currentEndpoint = 'https://concurrent.example.com/v1';
          return Response.json({ ok: true, value: replacement });
        }
        if (body.setting === 'harness.apiKey' && body.expectedEndpoint !== currentEndpoint) {
          return Response.json({ ok: false, error: `Rejected ${body.value}` }, { status: 409 });
        }
      }
      return Response.json({ ok: true });
    }));
    await act(async () => render(<ConsoleProvider><ModelRoutesTab /><ToastHost /></ConsoleProvider>));
    const url = await screen.findByRole('textbox', { name: /模型接口地址/ });
    const key = await screen.findByLabelText('对话模型接口 API 密钥（harness.apiKey）');
    fireEvent.change(url, { target: { value: reset ? '' : replacement } });
    fireEvent.change(key, { target: { value: 'synthetic-test-secret' } });
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: '保存密钥' })); });
    expect(writes).toEqual([{
      path: expectedPath, setting: 'harness.apiBaseUrl', expectedRevision: revision,
      ...(reset ? {} : { value: replacement }),
    }, ...(afterEndpoint ? [{
      path: '/api/settings/set', setting: 'harness.apiKey',
      expectedEndpoint: replacement, value: 'synthetic-test-secret',
    }] : [])]);
    expect(url).toHaveValue(afterEndpoint ? currentEndpoint : reset ? '' : replacement);
    expect(key).toHaveValue('synthetic-test-secret');
    expect(screen.queryByText(/synthetic-test-secret/)).toBeNull();
  });

  it('distinguishes storedNone from unset global firstRoute and shows route source in the conversation table', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn<typeof fetch>(async (input) => {
        const url = typeof input === 'string' ? input : input.toString();
        let payload: Record<string, unknown> = { ok: true };
        if (url === '/api/auth/status') {
          payload = { ok: true, passwordSet: true, authenticated: true, authKind: 'browser' };
        } else if (url === '/api/settings') {
          payload = { ok: true, settings: [] };
        } else if (url === '/api/settings/models') {
          payload = {
            ok: true,
            setting: 'conversation.route',
            firstRoute: 'backup',
            chainState: 'ready', decisionState: 'off', firstRouteIndex: 1,
            routes: [
              { id: 'primary', model: 'gpt-5', reasoningEffort: null, maxOutputTokens: null, retry429: false },
              { id: 'backup', model: 'gpt-4.1', reasoningEffort: null, maxOutputTokens: null, retry429: true },
            ],
            conversations: [
              {
                conversation: 'group:101',
                admitted: true,
                stored: null,
                storedNone: true,
                route: null,
                inChain: false,
                order: ['primary', 'backup'],
              },
              {
                conversation: 'group:102',
                admitted: true,
                stored: null,
                storedNone: false,
                route: 'backup',
                inChain: true,
                order: ['backup', 'primary'],
              },
              {
                conversation: 'group:103',
                admitted: true,
                stored: 'primary',
                storedNone: false,
                route: 'primary',
                inChain: true,
                order: ['primary', 'backup'],
              },
              {
                conversation: 'group:104',
                admitted: true,
                stored: 'retired',
                storedNone: false,
                route: 'retired',
                inChain: false,
                order: ['primary', 'backup'],
              },
            ],
          };
        } else if (url === '/api/socialV2/states') {
          payload = { ok: true, conversations: [] };
        } else if (url === '/api/pending') {
          payload = { ok: true, pending: [] };
        } else if (url === '/api/qq/login') {
          payload = { ok: true, state: 'ready' };
        }
        return new Response(JSON.stringify(payload), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        });
      }),
    );

    await act(async () => {
      render(
        <ConsoleProvider>
          <ModelRoutesTab />
        </ConsoleProvider>,
      );
    });

    const row101 = (await screen.findByText('group:101')).closest('tr')!;
    expect(row101).toHaveTextContent('已设为空（按链顺序）');
    expect(row101).toHaveTextContent('配置顺序（已设为空）');
    expect(row101).not.toHaveTextContent('跟随全局');

    const row102 = screen.getByText('group:102').closest('tr')!;
    expect(row102).toHaveTextContent('跟随全局');
    expect(row102).toHaveTextContent('在链内（全局首选）');

    const row103 = screen.getByText('group:103').closest('tr')!;
    expect(row103).toHaveTextContent('在链内（会话指定）');

    const row104 = screen.getByText('group:104').closest('tr')!;
    expect(row104).toHaveTextContent('链外已回落（会话指定）');
  });

  it('shows decision route badge and out-of-chain warning in ModelRoutesTab', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn<typeof fetch>(async (input) => {
        const url = typeof input === 'string' ? input : input.toString();
        let payload: Record<string, unknown> = { ok: true };
        if (url === '/api/auth/status') {
          payload = { ok: true, passwordSet: true, authenticated: true, authKind: 'browser' };
        } else if (url === '/api/settings') {
          payload = {
            ok: true,
            settings: [
              {
                scope: 'global', key: 'harness.decision.route',
                label: 'Decision call route',
                hint: 'decision route',
                group: 'model and cost',
                applies: 'live',
                value: 'retired-fast',
                kind: { type: 'route id', maxChars: 64 },
              },
              {
                scope: 'global', key: 'harness.decision.timeoutMs',
                label: 'Decision call timeout',
                hint: 'decision timeout',
                group: 'model and cost',
                applies: 'live',
                value: 5000,
                kind: { type: 'integer', min: 1000, max: 15000 },
              },
            ],
          };
        } else if (url === '/api/settings/models') {
          payload = {
            ok: true,
            setting: 'conversation.route',
            firstRoute: 'primary',
            chainState: 'ready',
            decisionState: 'missing',
            decisionRouteIndex: null,
            firstRouteIndex: 0,
            decisionRoute: 'retired-fast',
            decisionRouteInChain: false,
            decisionRouteWarning:
              "Decision route 'retired-fast' is not in harness.routes; decision calls are inactive until restored or updated",
            routes: [
              { id: 'primary', model: 'gpt-5', reasoningEffort: null, maxOutputTokens: null, retry429: false },
            ],
            conversations: [],
          };
        } else if (url === '/api/socialV2/states') {
          payload = { ok: true, conversations: [] };
        } else if (url === '/api/pending') {
          payload = { ok: true, pending: [] };
        } else if (url === '/api/qq/login') {
          payload = { ok: true, state: 'ready' };
        }
        return new Response(JSON.stringify(payload), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        });
      }),
    );

    await act(async () => {
      render(
        <ConsoleProvider>
          <ModelRoutesTab />
        </ConsoleProvider>,
      );
    });

    const alert = await screen.findByRole('alert');
    expect(alert.textContent).toContain('retired-fast');
    expect(screen.getByText('轻量决策路由（harness.decision.route）')).toBeInTheDocument();
  });
});
