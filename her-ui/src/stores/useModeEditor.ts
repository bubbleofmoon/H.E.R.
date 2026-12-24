import { useCallback, useEffect, useLayoutEffect, useRef, useState } from 'react';
import { subscribeSession } from '../api/client';
import { sameSelection, selectionOf, type ModeSelection } from '../api/run';
import { MODE_OPTIONS } from '../utils/participationMode';
import { useConsole } from './consoleStore';

interface ModeDraft {
  expected: ModeSelection;
  mode: string;
  preset: string;
}

function submitted(edit: ModeDraft): ModeSelection {
  return {
    mode: edit.mode,
    closedAgentPreset: edit.mode === 'closed-agent' ? edit.preset.trim() : edit.expected.closedAgentPreset,
  };
}

function matchesCommittedDraft(edit: ModeDraft, committed: ModeSelection): boolean {
  return edit.mode === committed.mode &&
    (edit.mode !== 'closed-agent' || edit.preset === committed.closedAgentPreset);
}

export function useModeEditor() {
  const { statusDetail, statusPhase, modeSaving, commitMode } = useConsole();
  const saved = statusDetail ? selectionOf(statusDetail) : null;
  const [draft, setDraft] = useState<ModeDraft | null>(null);
  const mode = draft?.mode ?? saved?.mode ?? '';
  const preset = draft?.preset ?? saved?.closedAgentPreset ?? '';
  const supported = MODE_OPTIONS.some(option => option.value === saved?.mode);
  const available = statusPhase === 'ready' && supported;
  const conflict = Boolean(available && draft && saved && !sameSelection(draft.expected, saved));
  const canSave = Boolean(draft && available && !modeSaving && !conflict &&
    MODE_OPTIONS.some(option => option.value === draft.mode));

  const discard = useCallback(() => setDraft(null), [setDraft]);
  useEffect(() => subscribeSession(discard), [discard]);
  const change = (nextMode: string, nextPreset: string) => {
    if (!available || !saved) return;
    const next = { expected: draft?.expected ?? saved, mode: nextMode, preset: nextPreset };
    const unchanged = nextMode === 'closed-agent'
      ? saved.mode === 'closed-agent' && nextPreset === saved.closedAgentPreset
      : sameSelection(submitted(next), saved);
    setDraft(!modeSaving && unchanged ? null : next);
  };

  // A page save may pause for confirmation or write settings before reaching this draft.
  const eligible = useRef<ModeDraft | null>(null);
  useLayoutEffect(() => {
    eligible.current = canSave ? draft : null;
    return () => { eligible.current = null; };
  }, [canSave, draft]);
  const save = useCallback(async () => {
    if (!draft || draft !== eligible.current) return;
    const next = submitted(draft);
    if (await commitMode(next, draft.expected)) {
      // Keep later typing against our confirmed commit. A discarded draft stays discarded.
      setDraft(current => current && current !== draft && !matchesCommittedDraft(current, next)
        ? { ...current, expected: next } : null);
    }
  }, [commitMode, draft, setDraft]);

  return { mode, preset, draft, supported, available, conflict, canSave, saving: modeSaving, change, save, discard };
}
