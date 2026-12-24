import { afterEach, describe, expect, it, vi } from 'vitest';
import { saveMode } from './run';

describe('mode response normalization', () => {
  afterEach(() => vi.unstubAllGlobals());

  it('canonicalizes an accepted alias and missing preset like a status readback', async () => {
    vi.stubGlobal('fetch', vi.fn<typeof fetch>(async () =>
      Response.json({ ok: true, mode: 'simulation' }),
    ));

    await expect(saveMode(
      { mode: 'mimic', closedAgentPreset: '' },
      { mode: 'chatonly', closedAgentPreset: 'saved' },
    )).resolves.toEqual({ mode: 'mimic', closedAgentPreset: '' });
  });
});
