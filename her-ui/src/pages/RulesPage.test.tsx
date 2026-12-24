import React from 'react';
import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { ConfirmModal } from '../components/Primitives';
import { ConsoleProvider, useConsole } from '../stores/consoleStore';
import { RulesPage } from './RulesPage';

describe('RulesPage', () => {
  beforeEach(() => {
    window.history.replaceState(null, '', '/rules');
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  function auditFixture(failedRead = () => Response.json({ ok: false, error: 'refresh offline' }, { status: 503 })) {
    const setting = 'rules.boundary.pushBack';
    const changes = Array.from({ length: 20 }, (_, i) => ({
      entry: 43 - i, setting, scope: 'global', atMs: Date.UTC(2025, 1, 1),
      actor: i === 0 ? 'fixture editor' : 'operator', source: i === 0 ? 'undo' : 'reset',
      old: i === 1 ? null : true, new: i === 0 ? null : false,
      oldStoredNone: i === 1, newStoredNone: false,
    }));
    const rule = {
      id: setting, category: 'boundary', label: '示例规则', description: 'Fixture rule', default: true,
      requiresConfirm: false, enabled: true, lastAudit: changes[0],
    };
    const reply = { ok: true, rules: [rule], historyAvailable: true, recentAudit: changes };
    const posts: unknown[] = [];
    let failed = false;
    vi.stubGlobal('fetch', vi.fn<typeof fetch>(async (input, init) => {
      const path = String(input);
      if (path === '/api/auth/status') return Response.json({ ok: true, passwordSet: true, authenticated: true, authKind: 'browser' });
      if (path === '/api/rules') {
        if (failed) return failedRead();
        return Response.json(reply);
      }
      if (path === '/api/rules/toggle') {
        const body = JSON.parse(String(init?.body));
        posts.push(body);
        rule.enabled = body.enabled;
        failed = true;
        return Response.json({ ok: true, id: rule.id, enabled: rule.enabled, rule: { ...rule, lastAudit: null }, historyAvailable: false, changed: true });
      }
      return Response.json({ ok: true, settings: [], conversations: [], pending: [] });
    }));
    return { reply, posts, restore: () => { failed = false; } };
  }

  it('displays every counted entry with recorded identity, attribution and before/after values', async () => {
    auditFixture();
    render(<ConsoleProvider><RulesPage /></ConsoleProvider>);
    const history = await screen.findByRole('list', { name: '最近规则变更' });
    const entries = within(history).getAllByRole('listitem');
    expect(entries).toHaveLength(20);
    expect(screen.getByText('20 条')).toBeVisible();
    expect(entries[0]).toHaveTextContent('#43');
    expect(entries[0]).toHaveTextContent('fixture editor');
    expect(entries[0]).toHaveTextContent('undo');
    expect(entries[0]).toHaveTextContent('开启 → 未设置');
    expect(entries[1]).toHaveTextContent('空值 → 关闭');
    expect(entries[19]).toHaveTextContent('#24');
    expect(screen.getAllByText(/fixture editor/)).toHaveLength(2);
    expect(screen.queryByText(/administrator/)).toBeNull();
  });

  it.each([true, false])('distinguishes verified empty from unreadable history (%s)', async available => {
    const { reply } = auditFixture();
    Object.assign(reply, { historyAvailable: available, recentAudit: [], rules: [{ ...reply.rules[0], lastAudit: null }] });
    render(<ConsoleProvider><RulesPage /></ConsoleProvider>);
    expect(await screen.findByRole('switch')).toHaveAttribute('aria-checked', 'true');
    expect(screen.getByText(available ? '暂无规则变更记录。' : /规则变更历史暂不可用/)).toBeVisible();
  });

  it('retains the confirmed switch and retries only the read after a failed refresh', async () => {
    const { posts, restore } = auditFixture();
    render(<ConsoleProvider><RulesPage /></ConsoleProvider>);
    fireEvent.click(await screen.findByRole('switch'));
    expect(await screen.findByText(/refresh offline/)).toBeVisible();
    expect(screen.getByRole('switch')).toHaveAttribute('aria-checked', 'false');
    expect(screen.queryByText(/fixture editor/)).toBeNull();
    expect(posts).toHaveLength(1);
    restore();
    fireEvent.click(screen.getByRole('button', { name: '重试' }));
    expect(await screen.findByRole('list', { name: '最近规则变更' })).toBeVisible();
    expect(posts).toHaveLength(1);
    expect(screen.getByRole('switch')).toHaveAttribute('aria-checked', 'false');
  });

  it('keeps verified switches when history fields are missing or malformed', async () => {
    const { reply } = auditFixture();
    Object.assign(reply.recentAudit[0], { old: undefined });
    render(<ConsoleProvider><RulesPage /></ConsoleProvider>);
    expect(await screen.findByRole('switch')).toHaveAttribute('aria-checked', 'true');
    expect(screen.getByText(/规则变更历史暂不可用/)).toBeVisible();
    expect(screen.queryByText(/fixture editor/)).toBeNull();
    Object.assign(reply, { recentAudit: undefined });
    fireEvent.click(screen.getByRole('button', { name: '刷新规则' }));
    await waitFor(() => expect(screen.getByRole('switch')).toBeEnabled());
    expect(screen.getByText(/规则变更历史暂不可用/)).toBeVisible();
  });

  it('retains a committed switch if the next HTTP 200 is missing the rule list', async () => {
    const { posts, restore } = auditFixture(() => Response.json({ ok: true }));
    render(<ConsoleProvider><RulesPage /></ConsoleProvider>);
    fireEvent.click(await screen.findByRole('switch'));
    const retry = await screen.findByRole('button', { name: '重试' });
    expect(screen.getByRole('switch')).toHaveAttribute('aria-checked', 'false');
    restore();
    fireEvent.click(retry);
    expect(await screen.findByRole('list', { name: '最近规则变更' })).toBeVisible();
    expect(posts).toHaveLength(1);
  });

  it('refreshes both the switch and audit after a settings drawer save', async () => {
    function Drawer() {
      const { saveSetting } = useConsole();
      return <button onClick={() => void saveSetting('rules.boundary.pushBack', false)}>save in drawer</button>;
    }
    const { reply } = auditFixture();
    render(<ConsoleProvider><RulesPage /><Drawer /></ConsoleProvider>);
    expect(await screen.findByRole('switch')).toHaveAttribute('aria-checked', 'true');
    reply.rules[0].enabled = false;
    reply.rules[0].lastAudit.actor = 'drawer owner';
    fireEvent.click(screen.getByText('save in drawer'));
    await waitFor(() => expect(screen.getByRole('switch')).toHaveAttribute('aria-checked', 'false'));
    expect(screen.getAllByText(/drawer owner/)).toHaveLength(2);
  });

  it('waits for an earlier mount’s pending toggle before exposing its replacement', async () => {
    const { posts } = auditFixture();
    const base = globalThis.fetch;
    let finish!: () => void;
    const held = new Promise<void>(resolve => { finish = resolve; });
    vi.stubGlobal('fetch', vi.fn<typeof fetch>(async (input, init) => {
      if (String(input) === '/api/rules/toggle') await held;
      return base(input, init);
    }));
    const view = render(<ConsoleProvider><RulesPage key="first" /></ConsoleProvider>);
    fireEvent.click(await screen.findByRole('switch'));
    view.rerender(<ConsoleProvider><RulesPage key="second" /></ConsoleProvider>);
    await act(async () => { await Promise.resolve(); });
    try {
      expect(screen.queryByRole('switch')).toBeNull();
    } finally {
      await act(async () => finish());
    }
    expect(await screen.findByRole('button', { name: '重试' })).toBeVisible();
    expect(posts).toHaveLength(1);
  });

  it('lists rules by category, toggles non-red-line directly, and requires ConfirmModal to disable red lines', async () => {
    const toggleCalls: Array<Record<string, unknown>> = [];
    let noLeaksEnabled = true;
    let admitAiEnabled = true;
    let crisisEnabled = true;
    let crisisAlertEnabled = true;

    const buildRules = () => [
      {
        id: 'rules.redLines.noLeaks',
        category: 'redLine',
        label: '禁止外泄隐私与内部标识',
        description: '由桥接层在出站发送前拦截内部令牌与敏感标识。',
        enabled: noLeaksEnabled,
        default: true,
        requiresConfirm: true,
        lastAudit: null,
      },
      {
        id: 'rules.triggered.admitAi',
        category: 'triggered',
        label: '坦诚回应 AI 身份追问',
        description: '当用户认真追问是否为 AI 时，仅在该轮注入承认指令。',
        enabled: admitAiEnabled,
        default: true,
        requiresConfirm: false,
        lastAudit: null,
      },
      {
        id: 'rules.triggered.crisis',
        category: 'triggered',
        label: '危机信号认真回应（按轮触发）',
        description: '命中自伤、轻生等危机关键词时，仅本轮注入认真回应与引导真实求助的指令。',
        enabled: crisisEnabled,
        default: true,
        requiresConfirm: false,
        lastAudit: null,
      },
      {
        id: 'rules.triggered.crisisAlert',
        category: 'triggered',
        label: '危机信号私聊通知管理员',
        description: '触发危机规则时向管理员发送私聊提醒，关闭仅抑制通知。',
        enabled: crisisAlertEnabled,
        default: true,
        requiresConfirm: false,
        lastAudit: null,
      },
      {
        id: 'rules.boundary.pushBack',
        category: 'boundary',
        label: '保留拒绝与反驳边界',
        description: '被刻意为难或提出过分要求时可以拒绝或呛回去。',
        enabled: true,
        default: true,
        requiresConfirm: false,
        lastAudit: null,
      },
    ];

    vi.stubGlobal(
      'fetch',
      vi.fn<typeof fetch>(async (input, init) => {
        const url = typeof input === 'string' ? input : input.toString();
        let payload: Record<string, unknown> = { ok: true };
        if (url === '/api/auth/status') {
          payload = { ok: true, passwordSet: true, authenticated: true, authKind: 'browser' };
        } else if (url === '/api/rules') {
          payload = { ok: true, rules: buildRules(), historyAvailable: true, recentAudit: [] };
        } else if (url === '/api/rules/toggle') {
          const body = JSON.parse(String(init?.body ?? '{}')) as {
            id: string;
            enabled: boolean;
            confirm?: boolean;
          };
          toggleCalls.push(body);
          if (body.id === 'rules.redLines.noLeaks') {
            noLeaksEnabled = body.enabled;
          } else if (body.id === 'rules.triggered.admitAi') {
            admitAiEnabled = body.enabled;
          } else if (body.id === 'rules.triggered.crisis') {
            crisisEnabled = body.enabled;
          } else if (body.id === 'rules.triggered.crisisAlert') {
            crisisAlertEnabled = body.enabled;
          }
          const updated = buildRules().find((r) => r.id === body.id);
          payload = {
            ok: true,
            id: body.id,
            enabled: body.enabled,
            changed: true,
            historyAvailable: true,
            rule: updated,
          };
        } else if (url === '/api/settings') {
          payload = { ok: true, settings: [] };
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
          <RulesPage />
          <ConfirmModal />
        </ConsoleProvider>,
      );
    });

    expect(await screen.findByText('禁止外泄隐私与内部标识')).toBeInTheDocument();
    expect(screen.getByText('坦诚回应 AI 身份追问')).toBeInTheDocument();
    expect(screen.getByText('危机信号认真回应（按轮触发）')).toBeInTheDocument();
    expect(screen.getByText('危机信号私聊通知管理员')).toBeInTheDocument();
    expect(screen.getByText('保留拒绝与反驳边界')).toBeInTheDocument();

    const admitAiSwitch = screen.getByRole('switch', { name: '坦诚回应 AI 身份追问' });
    await act(async () => {
      fireEvent.click(admitAiSwitch);
    });
    expect(toggleCalls).toEqual([{ id: 'rules.triggered.admitAi', enabled: false }]);

    const crisisAlertSwitch = screen.getByRole('switch', { name: '危机信号私聊通知管理员' });
    await act(async () => {
      fireEvent.click(crisisAlertSwitch);
    });
    expect(toggleCalls).toEqual([
      { id: 'rules.triggered.admitAi', enabled: false },
      { id: 'rules.triggered.crisisAlert', enabled: false },
    ]);

    const noLeaksSwitch = screen.getByRole('switch', { name: '禁止外泄隐私与内部标识' });
    await act(async () => {
      fireEvent.click(noLeaksSwitch);
    });
    expect(toggleCalls).toHaveLength(2);
    const confirmBtn = await screen.findByRole('button', { name: '确认关闭红线' });
    await act(async () => {
      fireEvent.click(confirmBtn);
    });
    expect(toggleCalls).toEqual([
      { id: 'rules.triggered.admitAi', enabled: false },
      { id: 'rules.triggered.crisisAlert', enabled: false },
      { id: 'rules.redLines.noLeaks', enabled: false, confirm: true },
    ]);
  });

  it('shows noLeaks dependencyNote when effectiveEnabled is false and keeps ConfirmModal open with inlineError on 500', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn<typeof fetch>(async (input) => {
        const url = typeof input === 'string' ? input : input.toString();
        if (url === '/api/auth/status') {
          return new Response(
            JSON.stringify({ ok: true, passwordSet: true, authenticated: true, authKind: 'browser' }),
            { status: 200, headers: { 'content-type': 'application/json' } },
          );
        }
        if (url === '/api/rules') {
          return new Response(
            JSON.stringify({
              ok: true,
              rules: [
                {
                  id: 'rules.redLines.noLeaks',
                  category: 'redLine',
                  label: '禁止外发泄露',
                  description: '出站防泄密红线',
                  enabled: true,
                  effectiveEnabled: false,
                  dependencyNote: '全局配置 security.outboundGuard 当前为 false，出站防泄密拦截暂未生效。',
                  default: true,
                  requiresConfirm: true,
                  lastAudit: null,
                },
              ],
              recentAudit: [],
            }),
            { status: 200, headers: { 'content-type': 'application/json' } },
          );
        }
        if (url === '/api/rules/toggle') {
          return new Response(JSON.stringify({ ok: false, error: 'settings store unavailable' }), {
            status: 500,
            headers: { 'content-type': 'application/json' },
          });
        }
        return new Response(JSON.stringify({ ok: true, settings: [], conversations: [], pending: [] }), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        });
      }),
    );

    await act(async () => {
      render(
        <ConsoleProvider>
          <RulesPage />
          <ConfirmModal />
        </ConsoleProvider>,
      );
    });

    expect(
      await screen.findByText(/全局配置 security\.outboundGuard 当前为 false/),
    ).toBeInTheDocument();
    expect(screen.getByText('未生效（前置开关关闭）')).toBeInTheDocument();

    const sw = screen.getByRole('switch', { name: '禁止外发泄露' });
    await act(async () => {
      fireEvent.click(sw);
    });
    const confirmBtn = await screen.findByRole('button', { name: '确认关闭红线' });
    await act(async () => {
      fireEvent.click(confirmBtn);
    });

    const alert = await screen.findByRole('alert');
    expect(alert).toHaveTextContent(/settings store unavailable/);
    expect(screen.getByRole('dialog')).toBeInTheDocument();
  });

  it('renders load error via Callout role="alert" with retry action', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn<typeof fetch>(async (input) => {
        const url = typeof input === 'string' ? input : input.toString();
        if (url === '/api/auth/status') {
          return new Response(
            JSON.stringify({ ok: true, passwordSet: true, authenticated: true, authKind: 'browser' }),
            { status: 200, headers: { 'content-type': 'application/json' } },
          );
        }
        if (url === '/api/rules') {
          return new Response(JSON.stringify({ ok: false, error: 'rules backend offline' }), {
            status: 500,
            headers: { 'content-type': 'application/json' },
          });
        }
        return new Response(JSON.stringify({ ok: true, settings: [], conversations: [], pending: [] }), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        });
      }),
    );

    await act(async () => {
      render(
        <ConsoleProvider>
          <RulesPage />
          <ConfirmModal />
        </ConsoleProvider>,
      );
    });

    const alert = await screen.findByRole('alert');
    expect(alert).toHaveTextContent(/rules backend offline/);
    expect(screen.getByRole('button', { name: '重试' })).toBeInTheDocument();
  });
});
