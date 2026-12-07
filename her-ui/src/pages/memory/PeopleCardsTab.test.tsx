import React from 'react';
import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { ConsoleProvider } from '../../stores/consoleStore';
import { PeopleCardsTab } from './PeopleCardsTab';

describe('PeopleCardsTab read-only card viewer, pending approval, and owner correction', () => {
  beforeEach(() => {
    window.history.replaceState(null, '', '/memory');
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  it('renders people list, read-only detail with version history and verbatim evidence, and submits approve/correct requests', async () => {
    const calls: Array<{ url: string; method: string; body?: string }> = [];
    const baseDetail = {
      ok: true,
      readOnly: true,
      card: {
        id: 1,
        personId: '1001',
        scope: 'private:8808',
        activeVersion: 1,
        pendingVersion: 2,
        updatedAt: 1000,
      },
      active: {
        version: {
          id: 10,
          cardId: 1,
          version: 1,
          summary: '喜欢早茶',
          provenance: 'inference',
          status: 'active',
          createdAt: 1000,
          sourceRun: 'digest:1',
        },
        evidence: [
          {
            id: 100,
            cardVersionId: 10,
            conversation: 'private:8808',
            scope: 'private',
            messageSeq: 5,
            quote: '今天去喝早茶',
            ownerFact: false,
            supersededBy: null,
            createdAt: 1000,
          },
        ],
      },
      pending: {
        version: {
          id: 11,
          cardId: 1,
          version: 2,
          summary: '喜欢早茶和徒步',
          provenance: 'inference',
          status: 'pending',
          createdAt: 2000,
          sourceRun: 'digest:2',
        },
        evidence: [
          {
            id: 101,
            cardVersionId: 11,
            conversation: 'private:8808',
            scope: 'private',
            messageSeq: 6,
            quote: '周末去徒步',
            ownerFact: false,
            supersededBy: null,
            createdAt: 2000,
          },
        ],
      },
      versions: [
        {
          version: {
            id: 11,
            cardId: 1,
            version: 2,
            summary: '喜欢早茶和徒步',
            provenance: 'inference',
            status: 'pending',
            createdAt: 2000,
            sourceRun: 'digest:2',
          },
          evidence: [
            {
              id: 101,
              cardVersionId: 11,
              conversation: 'private:8808',
              scope: 'private',
              messageSeq: 6,
              quote: '周末去徒步',
              ownerFact: false,
              supersededBy: null,
              createdAt: 2000,
            },
          ],
        },
        {
          version: {
            id: 10,
            cardId: 1,
            version: 1,
            summary: '喜欢早茶',
            provenance: 'inference',
            status: 'active',
            createdAt: 1000,
            sourceRun: 'digest:1',
          },
          evidence: [
            {
              id: 100,
              cardVersionId: 10,
              conversation: 'private:8808',
              scope: 'private',
              messageSeq: 5,
              quote: '今天去喝早茶',
              ownerFact: false,
              supersededBy: null,
              createdAt: 1000,
            },
          ],
        },
      ],
      affinity: {
        score: 50,
        band: '普通',
        pinned: false,
        version: 0,
        updatedAt: 0,
      },
    };

    vi.stubGlobal(
      'fetch',
      vi.fn<typeof fetch>(async (input, init) => {
        const url = typeof input === 'string' ? input : input.toString();
        const method = init?.method ?? 'GET';
        const body = typeof init?.body === 'string' ? init.body : undefined;
        calls.push({ url, method, body });

        let payload: Record<string, unknown> = { ok: true };
        if (url === '/api/auth/status') {
          payload = { ok: true, passwordSet: true, authenticated: true, authKind: 'browser' };
        } else if (url === '/api/settings') {
          payload = { ok: true, settings: [] };
        } else if (url.startsWith('/api/memory/people')) {
          payload = {
            ok: true,
            readOnly: true,
            people: [
              {
                personId: '1001',
                scope: 'private:8808',
                activeVersion: 1,
                pendingVersion: 2,
                activeCount: 1,
                pendingCount: 1,
                versionCount: 2,
                summary: '喜欢早茶',
                provenance: 'inference',
                updatedAt: 1000,
                affinity: {
                  score: 50,
                  band: '普通',
                  pinned: false,
                  version: 0,
                  updatedAt: 0,
                },
              },
            ],
          };
        } else if (url.startsWith('/api/memory/person?')) {
          payload = baseDetail;
        } else if (url === '/api/memory/person/affinity') {
          const parsed = body ? JSON.parse(body) : {};
          if (parsed.action === 'set') {
            payload = {
              ok: true,
              person: parsed.person,
              scope: parsed.scope,
              affinity: {
                score: parsed.score,
                band: '亲近',
                pinned: false,
                version: 1,
                updatedAt: 4000,
              },
            };
          } else if (parsed.action === 'pin') {
            payload = {
              ok: true,
              person: parsed.person,
              scope: parsed.scope,
              affinity: {
                score: 75,
                band: '亲近',
                pinned: parsed.pinned,
                version: 2,
                updatedAt: 5000,
              },
            };
          } else {
            payload = {
              ok: true,
              person: parsed.person,
              scope: parsed.scope,
              affinity: {
                score: 50,
                band: '普通',
                pinned: true,
                version: 3,
                updatedAt: 6000,
              },
            };
          }
        } else if (url === '/api/memory/person/approve') {
          payload = {
            ...baseDetail,
            card: { ...baseDetail.card, activeVersion: 2, pendingVersion: null },
            pending: null,
          };
        } else if (url === '/api/memory/person/correct') {
          payload = {
            ...baseDetail,
            card: { ...baseDetail.card, activeVersion: 3, pendingVersion: null },
            active: {
              version: {
                id: 12,
                cardId: 1,
                version: 3,
                summary: '只喝黑咖啡',
                provenance: 'owner_fact',
                status: 'active',
                createdAt: 3000,
                sourceRun: 'console:correct',
              },
              evidence: [],
            },
          };
        }

        return new Response(JSON.stringify(payload), {
          status: 200,
          headers: { 'Content-Type': 'application/json' },
        });
      }),
    );

    render(
      <ConsoleProvider>
        <PeopleCardsTab />
      </ConsoleProvider>,
    );

    await waitFor(() => {
      expect(screen.getAllByText('喜欢早茶').length).toBeGreaterThanOrEqual(2);
      expect(screen.getByText(/今天去喝早茶/)).toBeInTheDocument();
      expect(screen.getAllByText(/喜欢早茶和徒步/).length).toBeGreaterThanOrEqual(2);
    });

    fireEvent.click(screen.getByRole('button', { name: /通过待审版本/ }));
    await waitFor(() => {
      expect(calls.some((c) => c.url === '/api/memory/person/approve' && c.method === 'POST')).toBe(
        true,
      );
    });

    const newLineInput = screen.getByLabelText('纠正后的管理员事实 *');
    expect(screen.getByLabelText('作用域筛选').className).not.toContain('focus:outline-none');
    expect(screen.getByLabelText('要替代的原条目（可选，留空则追加事实）').className).not.toContain('focus:outline-none');
    expect(newLineInput.className).not.toContain('focus:outline-none');
    const personCardBtn = screen.getByRole('button', { name: /1001/ });
    expect(personCardBtn.className).not.toContain('focus:outline-none');
    fireEvent.change(newLineInput, { target: { value: '只喝黑咖啡' } });
    fireEvent.click(screen.getByRole('button', { name: '提交管理员事实' }));

    await waitFor(() => {
      expect(calls.some((c) => c.url === '/api/memory/person/correct' && c.method === 'POST')).toBe(
        true,
      );
      expect(screen.getByText('只喝黑咖啡')).toBeInTheDocument();
    });

    const affinityInput = screen.getByLabelText('亲密度分值 (0–100)');
    expect(affinityInput.className).not.toContain('focus:outline-none');

    // Clearing the input must never submit 0 to the backend.
    const affinityCallsBeforeBlank = calls.filter((c) => c.url === '/api/memory/person/affinity').length;
    fireEvent.change(affinityInput, { target: { value: '' } });
    fireEvent.submit(affinityInput.closest('form') as HTMLFormElement);
    expect(calls.filter((c) => c.url === '/api/memory/person/affinity').length).toBe(
      affinityCallsBeforeBlank,
    );

    fireEvent.change(affinityInput, { target: { value: '75' } });
    fireEvent.click(screen.getByRole('button', { name: '设置亲密度' }));
    await waitFor(() => {
      expect(calls.some((c) => c.url === '/api/memory/person/affinity' && c.body?.includes('"action":"set"'))).toBe(
        true,
      );
      expect(screen.getAllByText(/75\/100 · 亲近/).length).toBeGreaterThanOrEqual(1);
    });

    fireEvent.click(screen.getByRole('button', { name: '锁定亲密度' }));
    await waitFor(() => {
      expect(calls.some((c) => c.url === '/api/memory/person/affinity' && c.body?.includes('"action":"pin"'))).toBe(
        true,
      );
      expect(screen.getByText('已锁定')).toBeInTheDocument();
    });

    fireEvent.click(screen.getByRole('button', { name: '重置为 50' }));
    await waitFor(() => {
      expect(calls.some((c) => c.url === '/api/memory/person/affinity' && c.body?.includes('"action":"reset"'))).toBe(
        true,
      );
      expect(screen.getAllByText(/50\/100 · 普通/).length).toBeGreaterThanOrEqual(1);
    });
  });

  it('ignores stale affinity mutation responses after switching the selected person', async () => {
    const delayedResolvers: Array<(val: Response) => void> = [];
    const makeDetail = (personId: string, score: number, band: string) => ({
      ok: true,
      readOnly: true,
      card: {
        id: personId === '1001' ? 1 : 2,
        personId,
        scope: 'group:200',
        activeVersion: 1,
        pendingVersion: null,
        updatedAt: 1000,
      },
      active: {
        version: {
          id: 1,
          cardId: 1,
          version: 1,
          summary: `${personId} 摘要`,
          provenance: 'inference',
          status: 'active',
          createdAt: 1000,
          sourceRun: null,
        },
        evidence: [],
      },
      pending: null,
      versions: [],
      affinity: {
        score,
        band,
        pinned: false,
        version: 1,
        updatedAt: 1000,
      },
    });

    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL) => {
        const url = typeof input === 'string' ? input : input.toString();
        if (url === '/api/memory/people') {
          return new Response(
            JSON.stringify({
              ok: true,
              readOnly: true,
              people: [
                {
                  personId: '1001',
                  scope: 'group:200',
                  activeVersion: 1,
                  pendingVersion: null,
                  versionCount: 1,
                  activeCount: 1,
                  pendingCount: 0,
                  summary: '1001 摘要',
                  provenance: 'inference',
                  updatedAt: 1000,
                  affinity: { score: 80, band: '非常亲近', pinned: false, version: 1, updatedAt: 1000 },
                },
                {
                  personId: '2002',
                  scope: 'group:200',
                  activeVersion: 1,
                  pendingVersion: null,
                  versionCount: 1,
                  activeCount: 1,
                  pendingCount: 0,
                  summary: '2002 摘要',
                  provenance: 'inference',
                  updatedAt: 1000,
                  affinity: { score: 30, band: '冷淡', pinned: false, version: 1, updatedAt: 1000 },
                },
              ],
            }),
            { status: 200, headers: { 'Content-Type': 'application/json' } },
          );
        }
        if (url.startsWith('/api/memory/person?')) {
          const is2002 = url.includes('person=2002');
          return new Response(
            JSON.stringify(is2002 ? makeDetail('2002', 30, '冷淡') : makeDetail('1001', 80, '非常亲近')),
            { status: 200, headers: { 'Content-Type': 'application/json' } },
          );
        }
        if (url === '/api/memory/person/affinity') {
          return new Promise<Response>((resolve) => {
            delayedResolvers.push(resolve);
          });
        }
        return new Response(JSON.stringify({ ok: true }), {
          status: 200,
          headers: { 'Content-Type': 'application/json' },
        });
      }),
    );

    render(
      <ConsoleProvider>
        <PeopleCardsTab />
      </ConsoleProvider>,
    );

    await waitFor(() => {
      expect(screen.getAllByText(/80\/100 · 非常亲近/).length).toBeGreaterThanOrEqual(2);
    });

    const input = screen.getByLabelText('亲密度分值 (0–100)') as HTMLInputElement;
    fireEvent.change(input, { target: { value: '95' } });
    fireEvent.click(screen.getByRole('button', { name: '设置亲密度' }));

    // Switch to 2002 while 1001's affinity POST is still in-flight.
    fireEvent.click(screen.getByRole('button', { name: /2002/ }));
    await waitFor(() => {
      expect(screen.getByText('2002 · group:200')).toBeInTheDocument();
      expect(input.value).toBe('30');
    });

    // Resolve the stale 1001 response; 2002's detail and input must remain untouched.
    expect(delayedResolvers.length).toBe(1);
    delayedResolvers.shift()?.(
      new Response(
        JSON.stringify({
          ok: true,
          person: '1001',
          scope: 'group:200',
          affinity: { score: 95, band: '非常亲近', pinned: false, version: 2, updatedAt: 2000 },
        }),
        { status: 200, headers: { 'Content-Type': 'application/json' } },
      ),
    );
    await waitFor(() => {
      expect(screen.getByText('2002 · group:200')).toBeInTheDocument();
      expect(input.value).toBe('30');
    });
  });
});
