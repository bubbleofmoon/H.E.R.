import React from 'react';
import { act, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { ConfirmModal, StickySaveBar } from '../../components/Primitives';
import { ConsoleProvider } from '../../stores/consoleStore';
import { PersonaSuggestionsTab } from './PersonaSuggestionsTab';

describe('PersonaSuggestionsTab', () => {
  beforeEach(() => {
    window.history.replaceState(null, '', '/persona');
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  it('loads queue & autoRules, saves rules/resumes auto, approves, undoes, and rejects', async () => {
    let editMode: 'auto' | 'manual' = 'auto';
    let paused = true;
    let pauseReason: string | null = 'weeklyLimit';
    let pauseDetail: string | null = 'weekly cap reached';
    let perWeek = 3;
    let monthlyDriftPause = true;
    let parts = ['notes'];
    let notify = true;
    let activeVersion = 1;

    const suggestions: Array<{
      id: string;
      personaId: string;
      personaName: string;
      part: string;
      proposedText: string;
      reason: string;
      evidenceMessageIds: string[];
      mode: string;
      status: string;
      createdAt: number;
      appliedVersion: number | null;
      previousActiveVersion: number | null;
      undoState?: string;
      applicationOrigin?: string;
      applicationId?: string;
      currentVersion?: number;
      restoredVersion?: number;
    }> = [
      {
        id: 'ps_1',
        personaId: 'p1',
        personaName: '小汐',
        part: 'notes',
        proposedText: '聊到夜宵时更容易偏爱热汤面。',
        reason: '自己刚说过喜欢热汤面',
        evidenceMessageIds: ['m_self_1'],
        mode: 'manual',
        status: 'pending',
        createdAt: 1000,
        appliedVersion: null,
        previousActiveVersion: null,
      },
      {
        id: 'ps_2',
        personaId: 'p1',
        personaName: '小汐',
        part: 'core',
        proposedText: '说话简短但会记得约定。',
        reason: '自己反复强调过约定',
        evidenceMessageIds: ['m_self_2'],
        mode: 'manual',
        status: 'pending',
        createdAt: 1001,
        appliedVersion: null,
        previousActiveVersion: null,
      },
    ];

    const calls: Array<{ url: string; body?: Record<string, unknown> }> = [];

    vi.stubGlobal(
      'fetch',
      vi.fn<typeof fetch>(async (input, init) => {
        const url = typeof input === 'string' ? input : input.toString();
        const body = init?.body
          ? (JSON.parse(String(init.body)) as Record<string, unknown>)
          : undefined;
        let payload: Record<string, unknown> = { ok: true };
        if (url === '/api/auth/status') {
          payload = { ok: true, passwordSet: true, authenticated: true, authKind: 'browser' };
        } else if (url === '/api/settings') {
          payload = { ok: true, settings: [] };
        } else if (url === '/api/socialV2/states') {
          payload = { ok: true, conversations: [] };
        } else if (url === '/api/pending') {
          payload = { ok: true, pending: [] };
        } else if (url === '/api/qq/login') {
          payload = { ok: true, state: 'ready' };
        } else if (url === '/api/personas/suggestions') {
          payload = {
            ok: true,
            suggestions: suggestions.map((s) => ({ ...s })),
            autoPaused: paused ? { p1: { paused, reason: pauseReason, detail: pauseDetail } } : {},
            personas: [
              {
                id: 'p1',
                name: '小汐',
                activeVersion,
                editMode,
                autoRules: { parts, perWeek, monthlyDriftPause, notify },
                autoPaused: paused ? { paused, reason: pauseReason, detail: pauseDetail } : null,
                weeklyUsed: 1,
                monthlyDriftPercent: 4.0,
              },
            ],
          };
        } else if (url === '/api/personas/auto-rules') {
          calls.push({ url, body });
          if (body?.editMode === 'manual' || body?.editMode === 'auto') {
            editMode = body.editMode;
          }
          const rules = body?.autoRules as
            | { parts?: string[]; perWeek?: number; monthlyDriftPause?: boolean; notify?: boolean }
            | undefined;
          if (rules) {
            if (Array.isArray(rules.parts)) parts = rules.parts;
            if (typeof rules.perWeek === 'number') perWeek = rules.perWeek;
            if (typeof rules.monthlyDriftPause === 'boolean') {
              monthlyDriftPause = rules.monthlyDriftPause;
            }
            if (typeof rules.notify === 'boolean') notify = rules.notify;
          }
          if (body?.resume) {
            paused = false;
            pauseReason = null;
            pauseDetail = null;
          }
          payload = {
            ok: true,
            id: 'p1',
            activeVersion,
            editMode,
            autoRules: { parts, perWeek, monthlyDriftPause, notify },
            autoPaused: paused ? { paused, reason: pauseReason, detail: pauseDetail } : null,
            unchanged: false,
          };
        } else if (url === '/api/personas/suggestions/approve') {
          calls.push({ url, body });
          const target = suggestions.find((s) => s.id === body?.id);
          if (target) {
            target.status = 'approved';
            target.previousActiveVersion = activeVersion;
            activeVersion += 1;
            target.appliedVersion = activeVersion;
            target.currentVersion = activeVersion;
            target.applicationId = 'app-manual';
            target.applicationOrigin = 'manual';
            target.undoState = 'eligible';
          }
          payload = {
            ok: true,
            id: body?.id,
            personaId: 'p1',
            activeVersion,
            previousActiveVersion: activeVersion - 1,
            suggestion: target,
          };
        } else if (url === '/api/personas/suggestions/undo') {
          calls.push({ url, body });
          const target = suggestions.find((s) => s.id === body?.id);
          if (target) {
            target.status = 'reverted';
            activeVersion = target.previousActiveVersion ?? 1;
            target.currentVersion = activeVersion;
            target.restoredVersion = activeVersion;
            target.undoState = 'settled';
          }
          payload = {
            ok: true,
            id: body?.id,
            personaId: 'p1',
            personaName: '小汐',
            activeVersion,
            restoredVersion: activeVersion,
            suggestion: target,
          };
        } else if (url === '/api/personas/suggestions/reject') {
          calls.push({ url, body });
          const target = suggestions.find((s) => s.id === body?.id);
          if (target) {
            target.status = 'rejected';
          }
          payload = { ok: true, id: body?.id, suggestion: target };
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
          <PersonaSuggestionsTab />
          <ConfirmModal />
        </ConsoleProvider>,
      );
    });

    expect(await screen.findByText('聊到夜宵时更容易偏爱热汤面。')).toBeInTheDocument();
    const pausedStatus = screen.getByRole('status');
    expect(pausedStatus).toHaveTextContent(/weekly cap reached/);
    expect(screen.getByLabelText('自改模式 (editMode)').className).not.toContain('focus:outline-none');
    expect(screen.getByLabelText('每周自动次数上限').className).not.toContain('focus:outline-none');

    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: '恢复自动' }));
    });
    expect(screen.queryByText(/weekly cap reached/)).not.toBeInTheDocument();

    fireEvent.change(screen.getByLabelText('自改模式 (editMode)'), {
      target: { value: 'manual' },
    });
    fireEvent.change(screen.getByLabelText('每周自动次数上限'), {
      target: { value: '5' },
    });
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: '保存自改策略' }));
    });

    expect(
      calls.some(
        (c) =>
          c.url === '/api/personas/auto-rules' &&
          c.body?.editMode === 'manual' &&
          (c.body?.autoRules as { perWeek?: number })?.perWeek === 5,
      ),
    ).toBe(true);

    const approveButtons = screen.getAllByRole('button', { name: '批准' });
    fireEvent.click(approveButtons[0]);
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: '批准并应用' }));
    });
    expect(calls.some((c) => c.url === '/api/personas/suggestions/approve')).toBe(true);

    const undoBtn = await screen.findByRole('button', { name: '撤销' });
    fireEvent.click(undoBtn);
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: '一键撤销' }));
    });
    expect(calls.some((c) => c.url === '/api/personas/suggestions/undo')).toBe(true);

    fireEvent.click(screen.getByRole('button', { name: '拒绝' }));
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: '确认拒绝' }));
    });
    expect(calls.some((c) => c.url === '/api/personas/suggestions/reject')).toBe(true);
  });

  it('wires setDirtyEntry for unsaved rule edits and clears on discard and save', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn<typeof fetch>(async (input) => {
        const url = typeof input === 'string' ? input : input.toString();
        let payload: Record<string, unknown> = { ok: true };
        if (url === '/api/auth/status') {
          payload = { ok: true, passwordSet: true, authenticated: true, authKind: 'browser' };
        } else if (url === '/api/settings') {
          payload = { ok: true, settings: [] };
        } else if (url === '/api/socialV2/states') {
          payload = { ok: true, conversations: [] };
        } else if (url === '/api/pending') {
          payload = { ok: true, pending: [] };
        } else if (url === '/api/qq/login') {
          payload = { ok: true, state: 'ready' };
        } else if (url === '/api/personas/suggestions') {
          payload = {
            ok: true,
            suggestions: [],
            autoPaused: {},
            personas: [
              {
                id: 'p1',
                name: '小汐',
                activeVersion: 1,
                editMode: 'auto',
                autoRules: { parts: ['notes'], perWeek: 3, monthlyDriftPause: true, notify: true },
                autoPaused: null,
                weeklyUsed: 0,
                monthlyDriftPercent: 0,
              },
            ],
          };
        } else if (url === '/api/personas/auto-rules') {
          payload = { ok: true, id: 'p1', activeVersion: 2 };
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
          <PersonaSuggestionsTab />
          <StickySaveBar />
          <ConfirmModal />
        </ConsoleProvider>,
      );
    });

    await screen.findByLabelText('自改模式 (editMode)');
    expect(screen.queryByRole('button', { name: '放弃' })).not.toBeInTheDocument();

    fireEvent.change(screen.getByLabelText('自改模式 (editMode)'), {
      target: { value: 'manual' },
    });
    expect(await screen.findByRole('button', { name: '放弃' })).toBeInTheDocument();

    fireEvent.click(screen.getByRole('button', { name: '放弃' }));
    expect(screen.queryByRole('button', { name: '放弃' })).not.toBeInTheDocument();
    expect((screen.getByLabelText('自改模式 (editMode)') as HTMLSelectElement).value).toBe('auto');

    fireEvent.change(screen.getByLabelText('自改模式 (editMode)'), {
      target: { value: 'manual' },
    });
    expect(await screen.findByRole('button', { name: '保存' })).toBeInTheDocument();
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: '保存' }));
    });
    expect(screen.queryByRole('button', { name: '放弃' })).not.toBeInTheDocument();
  });

  it('renders loadError via Callout role="alert" when fetch fails', async () => {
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
        if (url === '/api/personas/suggestions') {
          return new Response(JSON.stringify({ ok: false, error: 'suggestions service down' }), {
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
          <PersonaSuggestionsTab />
          <ConfirmModal />
        </ConsoleProvider>,
      );
    });

    const alert = await screen.findByRole('alert');
    expect(alert).toHaveTextContent(/suggestions service down/);
  });
});
