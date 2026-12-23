import { apiRequest } from './client';

export type PersonaEditMode = 'auto' | 'manual';

export type PersonaSuggestionStatus = 'pending' | 'applied' | 'approved' | 'verifying' | 'rejected' | 'reverted' | 'revert-failed';

export interface PersonaAutoRules {
  parts: string[];
  perWeek: number;
  monthlyDriftPause: boolean;
  notify: boolean;
}

export interface PersonaAutoPauseState {
  paused: boolean;
  reason?: string | null;
  detail?: string | null;
  driftPercent?: number | null;
  pausedAt?: number | null;
}

export interface PersonaSuggestion {
  id: string;
  personaId: string;
  personaName: string;
  part: string;
  proposedText: string;
  reason: string;
  evidenceMessageIds: string[];
  mode: PersonaEditMode | string;
  status: PersonaSuggestionStatus | string;
  createdAt: number;
  applicationId?: string;
  recoveryId?: string;
  applicationOrigin?: 'manual' | 'auto' | 'narrowed';
  undoState?: 'eligible' | 'unavailable' | 'uncertain' | 'settled' | 'unknown';
  undoReason?: string;
  restoredVersion?: number;
  currentVersion?: number | null;
  resolvedAt?: number | null;
  resolvedBy?: string | null;
  appliedVersion?: number | null;
  previousActiveVersion?: number | null;
  queueReason?: string | null;
  rejectReason?: string | null;
  revertedReason?: string | null;
  checkerDecision?: {
    approved: boolean;
    reason?: string | null;
    model?: string | null;
    routeKind?: string | null;
  } | null;
}

export interface PersonaSuggestionSummary {
  id: string;
  name: string;
  activeVersion: number | null;
  editMode: PersonaEditMode | string;
  autoRules: PersonaAutoRules;
  autoPaused: PersonaAutoPauseState | null;
  weeklyUsed: number;
  monthlyDriftPercent: number;
}

export interface PersonaSuggestionsResponse {
  ok: boolean;
  suggestions: PersonaSuggestion[];
  autoPaused: Record<string, PersonaAutoPauseState>;
  personas: PersonaSuggestionSummary[];
}

export interface ApproveSuggestionResponse {
  ok: boolean;
  id: string;
  personaId: string;
  activeVersion: number;
  previousActiveVersion: number;
  suggestion: PersonaSuggestion;
}

export interface RejectSuggestionResponse {
  ok: boolean;
  id: string;
  suggestion: PersonaSuggestion;
}

export interface UndoSuggestionResponse {
  ok: boolean;
  id: string;
  personaId: string;
  personaName: string;
  restoredVersion: number;
  activeVersion: number | null;
  suggestion: PersonaSuggestion;
}

export interface UpdateAutoRulesPayload {
  id: string;
  editMode?: PersonaEditMode;
  autoRules?: PersonaAutoRules;
  resume?: boolean;
}

export interface UpdateAutoRulesResponse {
  ok: boolean;
  id: string;
  activeVersion: number | null;
  editMode: PersonaEditMode | string;
  autoRules: PersonaAutoRules;
  autoPaused: PersonaAutoPauseState | null;
  unchanged: boolean;
}

export async function fetchPersonaSuggestions(params?: {
  personaId?: string;
  status?: string;
}): Promise<PersonaSuggestionsResponse> {
  const q = new URLSearchParams();
  if (params?.personaId) q.set('personaId', params.personaId);
  if (params?.status) q.set('status', params.status);
  const query = q.toString();
  return apiRequest<PersonaSuggestionsResponse>(
    query ? `/api/personas/suggestions?${query}` : '/api/personas/suggestions',
    { method: 'GET' },
  );
}

export async function approvePersonaSuggestion(id: string): Promise<ApproveSuggestionResponse> {
  return apiRequest<ApproveSuggestionResponse>('/api/personas/suggestions/approve', {
    method: 'POST',
    body: { id },
  });
}

export async function rejectPersonaSuggestion(
  id: string,
  reason?: string,
): Promise<RejectSuggestionResponse> {
  return apiRequest<RejectSuggestionResponse>('/api/personas/suggestions/reject', {
    method: 'POST',
    body: {
      id,
      ...(reason?.trim() ? { reason: reason.trim() } : {}),
    },
  });
}

export async function recoverPersonaSuggestion(id: string, recoveryId: string) {
  return apiRequest<{ ok: true; id: string; status: 'pending' | 'applied' | 'reverted' }>('/api/personas/suggestions/recover', {
    method: 'POST',
    body: { id, recoveryId },
  });
}

export async function undoPersonaSuggestion(id: string, applicationId: string): Promise<UndoSuggestionResponse> {
  return apiRequest<UndoSuggestionResponse>('/api/personas/suggestions/undo', {
    method: 'POST',
    body: { id, applicationId },
  });
}

export async function updatePersonaAutoRules(
  payload: UpdateAutoRulesPayload,
): Promise<UpdateAutoRulesResponse> {
  return apiRequest<UpdateAutoRulesResponse>('/api/personas/auto-rules', {
    method: 'POST',
    body: payload,
  });
}
