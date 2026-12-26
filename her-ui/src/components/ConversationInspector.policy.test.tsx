import { render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { ConsoleProvider } from '../stores/consoleStore';
import { ConversationInspector } from './ConversationInspector';
import { ConfirmModal } from './Primitives';

const conversation = 'group:101';
const search = 'conversation.search';
const temporary = 'conversation.temporary';
const visual = 'conversation.automaticVisualInput';
const visualLabel = '自动附带图片和视频';
const visualRevision = '1'.repeat(64);
const route = 'conversation.route';
const routeRevision = 'e'.repeat(64);
const nextRouteRevision = 'f'.repeat(64);
const searchRevision = 'a'.repeat(64);
const temporaryRevision = 'b'.repeat(64);
const nextSearchRevision = 'c'.repeat(64);
const nextTemporaryRevision = 'd'.repeat(64);

function fixture() {
  const row = {
    conversation,
    admitted: true,
    automaticVisualInputStatus: 'enabled' as string | undefined,
    settings: {
      [visual]: { stored: null, storedNone: false, value: true },
      [search]: { stored: null, storedNone: false, value: 'managed' },
      [temporary]: { stored: false, storedNone: false, value: false },
      [route]: { stored: null, storedNone: false, value: 'first' },
    } as Record<string, Record<string, unknown>>,
  };
  const view = {
    ok: true,
    settings: [
      { key: search, global: 'webSearch.mode', default: 'route', scope: 'conversation' },
      { key: temporary, global: 'memory.temporary', default: false, scope: 'conversation' },
    ],
    conversations: [row],
    editRevisions: { [conversation]: { [search]: searchRevision, [temporary]: temporaryRevision, [route]: routeRevision, [visual]: visualRevision } },
    storeError: undefined as string | undefined,
  };
  const requests: { path: string; body: Record<string, unknown> }[] = [];
  const state = {
    row, view, requests,
    searchPolicy: {
      mode: 'managed', automation: 'off', provider: 'auto', providerOrder: 'default',
      explicitModel: false, endpointRestricted: false, maxUsesConfigured: false,
    },
    models: {
      ok: true, routes: [{ id: 'first', model: 'first', protocol: 'responses', search: 'off', health: { state: 'ok' } },
        { id: 'second', model: 'second', protocol: 'responses', search: 'off', health: { state: 'ok' } }],
      conversations: [{ conversation, admitted: true, stored: null as string | null, storedNone: false, route: 'first' as string | null, order: ['first', 'second'] }],
      storeError: undefined as string | undefined,
    },
    read: async () => Response.json(view),
    write: async (path: string, body: Record<string, unknown>): Promise<Response> => {
      throw new Error(`Unexpected POST ${path} for ${body.setting}`);
    },
  };
  vi.stubGlobal('fetch', vi.fn<typeof fetch>(async (input, init) => {
    const path = input.toString();
    if (init?.method === 'POST') {
      const body = JSON.parse(String(init.body));
      requests.push({ path, body });
      return state.write(path, body);
    }
    if (path === '/api/settings/conversations') return state.read();
    if (path === '/api/auth/status') {
      return Response.json({ ok: true, passwordSet: true, authenticated: true, authKind: 'browser' });
    }
    if (path === '/api/settings') {
      return Response.json({ ok: true, searchPolicy: state.searchPolicy, settings: [
        { key: 'webSearch.mode', value: 'managed', kind: { type: 'choice' } },
        { key: 'memory.temporary', value: true, kind: { type: 'switch' } },
      ] });
    }
    if (path === '/api/settings/models') return Response.json(state.models);
    if (path === '/api/settings/history?conversation=group%3A101') {
      return Response.json({ ok: true, entries: [
        { entry: 12, conversation, setting: temporary, old: null, new: false },
      ] });
    }
    return Response.json({
      ok: true, sessions: [], turns: [], paused: [], gaps: [], batches: [], pending: [],
      conversations: [], personas: [], overrides: {}, text: '',
    });
  }));
  return state;
}

async function openSettings() {
  const user = userEvent.setup();
  render(
    <ConsoleProvider>
      <ConversationInspector conversationKey={conversation} />
      <ConfirmModal />
    </ConsoleProvider>,
  );
  await user.click(await screen.findByRole('tab', { name: '单会话设置' }));
  return user;
}

describe('ConversationInspector conversation policies', () => {
  afterEach(() => { vi.unstubAllGlobals(); });

  it('exposes the automatic visual default, eligibility and privacy warning at keyboard focus', async () => {
    fixture();
    const user = await openSettings();
    const control = screen.getByRole('combobox', { name: visualLabel });
    screen.getByLabelText('单会话临时模式').focus();
    await user.tab();
    expect(control).toHaveFocus();
    expect(control).toHaveDisplayValue('使用默认值（开启）');
    expect(control).toHaveAccessibleDescription(/已保存为开启（默认）.*当前生效.*首选路由/);
    expect(control).toHaveAccessibleDescription(/普通聊天.*管理员代理.*原图和视频/);
    expect(control).toHaveAccessibleDescription(/拟人模式.*本次唤醒.*展示.*未读消息/);
    expect(control).toHaveAccessibleDescription(/本轮首次读到的新消息附件/);
    expect(control).toHaveAccessibleDescription(/完整原文件.*原声.*位置.*元数据.*模型只理解画面/);
    expect(control).toHaveAccessibleDescription(/图片工具.*语音转文字.*独立/);
  });

  it('opts out of automatic visual input and restores the default with the saved revision', async () => {
    const api = fixture();
    const offRevision = '2'.repeat(64);
    api.write = async (path) => {
      const reset = path.endsWith('/reset');
      api.row.settings[visual] = { stored: reset ? null : false, storedNone: false, value: reset };
      api.view.editRevisions[conversation][visual] = reset ? visualRevision : offRevision;
      api.row.automaticVisualInputStatus = reset ? 'enabled' : 'disabled';
      return Response.json({ ok: true });
    };
    const user = await openSettings();
    const control = screen.getByLabelText(visualLabel);
    await user.selectOptions(control, 'false');
    expect(control).toHaveAccessibleDescription(/已保存为开启（默认）.*当前生效/);
    await user.click(screen.getByRole('button', { name: '保存' }));
    expect(api.requests).toEqual([{
      path: '/api/settings/conversation/set',
      body: { conversation, setting: visual, value: false, expectedRevision: visualRevision },
    }]);
    await waitFor(() => expect(control).toHaveAccessibleDescription(/已保存为关闭（本会话指定）.*本会话已关闭/));
    await user.selectOptions(control, '');
    await user.click(screen.getByRole('button', { name: '保存' }));
    await waitFor(() => expect(control).toHaveAccessibleDescription(/已保存为开启（默认）.*当前生效/));
    expect(api.requests.slice(1)).toEqual([{
      path: '/api/settings/conversation/reset',
      body: { conversation, setting: visual, expectedRevision: offRevision },
    }]);
    expect(screen.queryByText('有未保存的更改')).toBeNull();
  });

  it.each([
    ['globalDisabled', /全局设置已禁止图片输入/],
    ['ineligibleRoute', /首选路由不支持/],
  ] as const)('explains visual input restriction %s without overriding the saved choice', async (status, reason) => {
    const api = fixture();
    api.row.automaticVisualInputStatus = status;
    await openSettings();
    const control = screen.getByLabelText(visualLabel);
    expect(control).toBeEnabled();
    expect(control).toHaveAccessibleDescription(/已保存为开启（默认）.*未生效/);
    expect(control).toHaveAccessibleDescription(reason);
  });

  it.each(['unavailable', 'unknown', 'missing', 'missing-revision', 'contradiction', 'bad-boolean'] as const)(
    'never displays a visual grant or writable default for %s data', async (fault) => {
      const api = fixture();
      if (fault === 'missing') api.row.automaticVisualInputStatus = undefined;
      if (fault === 'unknown' || fault === 'unavailable') api.row.automaticVisualInputStatus = fault;
      if (fault === 'missing-revision') api.read = async () => Response.json({ ...api.view, editRevisions: {} });
      if (fault === 'contradiction') api.row.settings[visual] = { stored: false, storedNone: false, value: false };
      if (fault === 'bad-boolean') api.row.settings[visual].value = 'true';
      await openSettings();
      const control = screen.getByLabelText(visualLabel);
      expect(control).toBeDisabled();
      expect(control).toHaveDisplayValue('暂不可用');
      expect(control).toHaveAccessibleDescription(/当前值暂不可用/);
      expect(control).not.toHaveAccessibleDescription(/当前生效|已保存为开启/);
      expect(screen.getByLabelText('单会话临时模式')).toBeEnabled();
    },
  );

  it.each(['read', 'write'] as const)('requires review of a stale visual %s even after editing again', async (stage) => {
    const api = fixture();
    const user = await openSettings();
    const control = screen.getByLabelText(visualLabel);
    await user.selectOptions(control, 'false');
    const changedRevision = '3'.repeat(64);
    const change = () => {
      api.row.settings[visual] = { stored: true, storedNone: false, value: true };
      api.view.editRevisions[conversation][visual] = changedRevision;
    };
    if (stage === 'read') change();
    api.write = async () => {
      change();
      return Response.json({ ok: false, code: 'settingsRevisionConflict' }, { status: 409 });
    };
    await user.click(screen.getByRole('button', { name: '保存' }));
    expect(await screen.findByRole('alert')).toHaveTextContent(/已在别处更改.*草稿/);
    expect(api.requests).toHaveLength(stage === 'read' ? 0 : 1);
    expect(control).toHaveValue('false');
    expect(control).toHaveAccessibleDescription(/已保存为开启（本会话指定）/);
    await user.selectOptions(control, '');
    expect(screen.getByRole('button', { name: '保存' })).toBeDisabled();
    await user.click(screen.getByRole('button', { name: '核对后保留草稿' }));
    api.write = async () => {
      api.row.settings[visual] = { stored: null, storedNone: false, value: true };
      api.view.editRevisions[conversation][visual] = visualRevision;
      return Response.json({ ok: true });
    };
    await user.click(screen.getByRole('button', { name: '保存' }));
    await waitFor(() => expect(control).toHaveAccessibleDescription(/已保存为开启（默认）/));
    expect(api.requests.at(-1)).toEqual({
      path: '/api/settings/conversation/reset',
      body: { conversation, setting: visual, expectedRevision: changedRevision },
    });
  });

  it('shows the saved source, effective value and first route cap separately from drafts', async () => {
    const { requests } = fixture();
    const user = await openSettings();
    const limit = await screen.findByRole('combobox', { name: '单会话检索限制' });
    const mode = screen.getByRole('combobox', { name: '单会话临时模式' });
    expect(limit).toHaveValue('');
    expect(mode).toHaveValue('false');
    expect(within(limit).queryByRole('option', { name: /Native/ })).toBeNull();
    expect(limit).toHaveAccessibleDescription(/当前限制.*最多 Managed.*继承全局.*首选路由.*Off/);
    expect(mode).toHaveAccessibleDescription(/当前关闭.*本会话指定.*当前会话.*长期学习/);
    await user.selectOptions(limit, 'off');
    await user.selectOptions(mode, 'true');
    expect(limit).toHaveAccessibleDescription(/当前限制.*最多 Managed/);
    expect(mode).toHaveAccessibleDescription(/当前关闭/);
    expect(requests).toHaveLength(0);
    await user.click(screen.getByRole('button', { name: '放弃' }));
    expect(limit).toHaveValue('');
    expect(mode).toHaveValue('false');
    expect(screen.queryByText('有未保存的更改')).toBeNull();
  });

  it('uses the saved search endpoint restriction in the first route ceiling', async () => {
    const api = fixture();
    api.row.settings[search] = { stored: 'route', storedNone: false, value: 'route' };
    api.models.routes[0].search = 'native';
    api.searchPolicy.mode = 'route';
    api.searchPolicy.endpointRestricted = true;
    await openSettings();
    expect(screen.getByLabelText('单会话检索限制')).toHaveAccessibleDescription(
      /首选路由互动检索上限：Managed.*本地检索设置要求 Managed/,
    );
  });

  it('writes typed overrides, then resets to checked global defaults with each new edit revision', async () => {
    const api = fixture();
    api.write = async (_path, body) => {
      const key = body.setting === search ? search : temporary;
      api.row.settings[key] = {
        stored: body.value ?? null, storedNone: false,
        value: body.value ?? (key === search ? 'managed' : true),
      };
      api.view.editRevisions[conversation][key] = key === search ? nextSearchRevision : nextTemporaryRevision;
      return Response.json({ ok: true, conversation, setting: key, value: body.value ?? null });
    };
    const user = await openSettings();
    const limit = screen.getByLabelText('单会话检索限制');
    const mode = screen.getByLabelText('单会话临时模式');
    await user.selectOptions(limit, 'route');
    await user.selectOptions(mode, 'true');
    await user.click(screen.getByRole('button', { name: '保存' }));
    await waitFor(() => expect(limit).toHaveAccessibleDescription(/跟随路由.*本会话指定/));
    expect(mode).toHaveAccessibleDescription(/当前开启.*本会话指定/);
    const set = '/api/settings/conversation/set';
    expect(api.requests).toEqual([
      { path: set, body: { conversation, setting: search, value: 'route', expectedRevision: searchRevision } },
      { path: set, body: { conversation, setting: temporary, value: true, expectedRevision: temporaryRevision } },
    ]);
    await user.selectOptions(limit, '');
    await user.selectOptions(mode, '');
    await user.click(screen.getByRole('button', { name: '保存' }));
    await waitFor(() => expect(limit).toHaveAccessibleDescription(/最多 Managed.*继承全局/));
    expect(mode).toHaveAccessibleDescription(/当前开启.*继承全局/);
    const reset = '/api/settings/conversation/reset';
    expect(api.requests.slice(2)).toEqual([
      { path: reset, body: { conversation, setting: search, expectedRevision: nextSearchRevision } },
      { path: reset, body: { conversation, setting: temporary, expectedRevision: nextTemporaryRevision } },
    ]);
    expect(screen.queryByText('有未保存的更改')).toBeNull();
  });

  it.each(['store', 'unknown', 'absent', 'explicit-null', 'unadmitted'] as const)(
    'shows no active policy or writable default for %s settings', async (fault) => {
      const api = fixture();
      if (fault === 'store') api.view.storeError = 'private error detail';
      if (fault === 'unknown') {
        api.row.settings[search].value = 'native';
        api.row.settings[temporary].value = 'false';
      }
      if (fault === 'absent') api.row.settings = {};
      if (fault === 'explicit-null') {
        api.row.settings[search].storedNone = true;
        api.row.settings[temporary].stored = null;
        api.row.settings[temporary].storedNone = true;
      }
      if (fault === 'unadmitted') api.row.admitted = false;
      await openSettings();
      for (const label of ['单会话检索限制', '单会话临时模式']) {
        const control = screen.getByLabelText(label);
        expect(control).toBeDisabled();
        expect(control).toHaveAccessibleDescription(/当前值暂不可用/);
        expect(control).toHaveDisplayValue('暂不可用');
      }
      expect(screen.queryByText(/private error detail/)).toBeNull();
      expect(screen.queryByRole('button', { name: '保存' })).toBeNull();
      expect(api.requests).toHaveLength(0);
    },
  );

  it.each(['read', 'write'] as const)('preserves a draft after a stale %s and requires review', async (stage) => {
    const api = fixture();
    const user = await openSettings();
    const limit = screen.getByLabelText('单会话检索限制');
    await user.selectOptions(limit, 'off');
    const change = () => {
      api.row.settings[search] = { stored: 'managed', storedNone: false, value: 'managed' };
      api.view.editRevisions[conversation][search] = nextSearchRevision;
    };
    if (stage === 'read') change();
    api.write = async () => {
      change();
      return Response.json({
        ok: false, code: 'settingsRevisionConflict',
        error: 'setting revision changed; refresh and review your draft',
      }, { status: 409 });
    };
    await user.click(screen.getByRole('button', { name: '保存' }));
    expect(await screen.findByRole('alert')).toHaveTextContent(/已在别处更改.*草稿/);
    expect(api.requests).toHaveLength(stage === 'write' ? 1 : 0);
    expect(limit).toHaveValue('off');
    expect(limit).toHaveAccessibleDescription(/最多 Managed.*本会话指定/);
    expect(screen.getByRole('button', { name: '保存' })).toBeDisabled();
    await user.click(screen.getByRole('button', { name: '核对后保留草稿' }));
    expect(screen.queryByRole('alert')).toBeNull();
    api.write = async () => {
      api.row.settings[search] = { stored: 'off', storedNone: false, value: 'off' };
      return Response.json({ ok: true });
    };
    await user.click(screen.getByRole('button', { name: '保存' }));
    await waitFor(() => expect(screen.queryByText('有未保存的更改')).toBeNull());
    expect(api.requests.at(-1)?.body).toEqual({
      conversation, setting: search, value: 'off', expectedRevision: nextSearchRevision,
    });
  });

  it.each([
    { reset: false, stage: 'read' }, { reset: false, stage: 'write' },
    { reset: true, stage: 'read' }, { reset: true, stage: 'write' },
  ])('retains a route draft after a stale set or reset %o', async ({ reset, stage }) => {
    const api = fixture();
    if (reset) {
      api.row.settings[route] = { stored: 'first', storedNone: false, value: 'first' };
      api.models.conversations[0].stored = 'first';
    }
    const user = await openSettings();
    const select = screen.getByLabelText('单会话模型路由');
    const choice = reset ? '' : 'second';
    await user.selectOptions(select, choice);
    const change = () => {
      api.row.settings[route] = reset
        ? { stored: null, storedNone: false, value: 'first' }
        : { stored: null, storedNone: true, value: null };
      api.models.conversations[0].stored = null;
      api.models.conversations[0].storedNone = !reset;
      api.models.conversations[0].route = reset ? 'first' : null;
      api.view.editRevisions[conversation][route] = nextRouteRevision;
    };
    if (stage === 'read') change();
    api.write = async () => {
      change();
      return Response.json({ ok: false, code: 'settingsRevisionConflict' }, { status: 409 });
    };
    await user.click(screen.getByRole('button', { name: '保存' }));
    expect(await screen.findByRole('alert')).toHaveTextContent(/已在别处更改.*草稿/);
    expect(api.requests).toHaveLength(stage === 'write' ? 1 : 0);
    if (stage === 'write') {
      expect(api.requests[0].body).toEqual({
        conversation, setting: route, expectedRevision: routeRevision, ...(reset ? {} : { value: choice }),
      });
    }
    expect(select).toHaveValue(choice);
    expect(screen.getByRole('button', { name: '保存' })).toBeDisabled();
    await user.click(screen.getByRole('button', { name: '核对后保留草稿' }));
    api.write = async () => {
      api.row.settings[route] = { stored: reset ? null : choice, storedNone: reset, value: reset ? null : choice };
      api.models.conversations[0].stored = reset ? null : choice;
      api.models.conversations[0].storedNone = reset;
      api.models.conversations[0].route = reset ? null : choice;
      return Response.json({ ok: true });
    };
    await user.click(screen.getByRole('button', { name: '保存' }));
    await waitFor(() => expect(screen.queryByText('有未保存的更改')).toBeNull());
    expect(api.requests.at(-1)?.body).toEqual({
      conversation, setting: route, expectedRevision: nextRouteRevision, ...(reset ? {} : { value: choice }),
    });
  });

  it('keeps a route readable but disables editing when its revision is missing', async () => {
    const api = fixture();
    delete (api.view.editRevisions[conversation] as Record<string, string>)[route];
    api.row.settings[route] = { stored: 'first', storedNone: false, value: 'first' };
    api.models.conversations[0].stored = 'first';
    await openSettings();
    const select = screen.getByLabelText('单会话模型路由');
    expect(select).toHaveValue('first');
    expect(select).toBeDisabled();
    expect(screen.getByText(/当前版本暂不可用/)).toBeInTheDocument();
    expect(api.requests).toEqual([]);
  });

  it('blocks a pending draft when the store becomes unavailable and lets the owner recheck it', async () => {
    const api = fixture();
    const user = await openSettings();
    const mode = screen.getByLabelText('单会话临时模式');
    await user.selectOptions(mode, 'true');
    api.view.storeError = 'unavailable';
    await user.click(screen.getByRole('button', { name: '保存' }));
    expect(await screen.findByRole('alert')).toHaveTextContent(/暂不可用.*草稿/);
    expect(mode).toHaveValue('true');
    expect(mode).toBeDisabled();
    expect(mode).toHaveAccessibleDescription(/当前值暂不可用/);
    expect(screen.getByRole('button', { name: '保存' })).toBeDisabled();
    api.view.storeError = undefined;
    await user.click(screen.getByRole('button', { name: '重新读取会话设置' }));
    await waitFor(() => expect(mode).toBeEnabled());
    expect(mode).toHaveValue('true');
    expect(mode).toHaveAccessibleDescription(/当前关闭/);
    expect(screen.getByRole('button', { name: '保存' })).toBeEnabled();
    expect(api.requests).toHaveLength(0);
  });

  it('keeps unrelated drafts through undo and suppresses a stale route ceiling on refresh failure', async () => {
    const api = fixture();
    api.row.settings[search] = { stored: 'route', storedNone: false, value: 'route' };
    api.models.routes[0].search = 'native';
    const user = await openSettings();
    const limit = screen.getByLabelText('单会话检索限制');
    expect(limit).toHaveAccessibleDescription(/首选路由互动检索上限：Managed/);
    await user.selectOptions(limit, 'off');
    await user.click(screen.getByRole('button', { name: '查看历史' }));
    await user.click(await screen.findByRole('button', { name: '撤销' }));
    api.write = async () => {
      api.row.settings[temporary] = { stored: null, storedNone: false, value: true };
      api.models.storeError = 'binding unavailable';
      return Response.json({ ok: true });
    };
    await user.click(await screen.findByRole('button', { name: '确认撤销' }));
    await waitFor(() => expect(screen.getByLabelText('单会话临时模式')).toHaveAccessibleDescription(/当前开启.*继承全局/));
    expect(limit).toHaveValue('off');
    expect(limit).toHaveAccessibleDescription(/首选路由互动检索上限：不可用/);
    expect(screen.getByText('有未保存的更改')).toBeInTheDocument();
    expect(api.requests).toEqual([{ path: '/api/settings/undo', body: { entry: 12 } }]);
  });

  it('keeps a newer choice through a delayed write and omits absent revisions', async () => {
    const api = fixture();
    api.row.settings[temporary] = { stored: null, storedNone: false, value: true };
    api.read = async () => Response.json({ ...api.view, editRevisions: undefined });
    let release!: () => void;
    const pending = new Promise<void>((resolve) => { release = resolve; });
    api.write = async () => {
      await pending;
      api.row.settings[temporary] = { stored: false, storedNone: false, value: false };
      return Response.json({ ok: true });
    };
    const user = await openSettings();
    const mode = screen.getByLabelText('单会话临时模式');
    await user.selectOptions(mode, 'false');
    await user.click(screen.getByRole('button', { name: '保存' }));
    await waitFor(() => expect(api.requests).toEqual([{
      path: '/api/settings/conversation/set', body: { conversation, setting: temporary, value: false },
    }]));
    await user.selectOptions(mode, '');
    release();
    await waitFor(() => expect(mode).toHaveAccessibleDescription(/当前关闭.*本会话指定/));
    expect(mode).toHaveValue('');
    expect(screen.getByRole('button', { name: '保存' })).toBeEnabled();
    expect(screen.queryByRole('alert')).toBeNull();
    await user.click(screen.getByRole('button', { name: '放弃' }));
    expect(mode).toHaveValue('false');
  });

  it('does not treat a repeated stale read as a new baseline after a reset conflict', async () => {
    const api = fixture();
    api.write = async () => Response.json({ ok: false, code: 'settingsRevisionConflict' }, { status: 409 });
    const user = await openSettings();
    const mode = screen.getByLabelText('单会话临时模式');
    await user.selectOptions(mode, '');
    await user.click(screen.getByRole('button', { name: '保存' }));
    expect(await screen.findByRole('alert')).toHaveTextContent(/草稿已保留/);
    expect(mode).toHaveValue('');
    expect(mode).toBeDisabled();
    expect(screen.getByRole('button', { name: '保存' })).toBeDisabled();
    expect(api.requests).toEqual([{
      path: '/api/settings/conversation/reset',
      body: { conversation, setting: temporary, expectedRevision: temporaryRevision },
    }]);
  });

  it('keeps history readable without offering undo for an unavailable setting', async () => {
    const api = fixture();
    delete api.row.settings[temporary];
    const user = await openSettings();
    expect(screen.getByLabelText('单会话检索限制')).toBeEnabled();
    expect(screen.getByLabelText('单会话临时模式')).toBeDisabled();
    await user.click(screen.getByRole('button', { name: '查看历史' }));
    expect(await screen.findByText(temporary)).toBeInTheDocument();
    expect(screen.getByRole('button', { name: '撤销' })).toBeDisabled();
    expect(api.requests).toHaveLength(0);
  });
});
