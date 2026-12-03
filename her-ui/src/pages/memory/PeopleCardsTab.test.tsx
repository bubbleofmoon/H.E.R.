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
              },
            ],
          };
        } else if (url.startsWith('/api/memory/person?')) {
          payload = baseDetail;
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
  });
});
