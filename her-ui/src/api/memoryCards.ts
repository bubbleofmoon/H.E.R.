import { apiRequest } from './client';

export interface ImpressionCard {
  id: number;
  personId: string;
  scope: string;
  activeVersion: number | null;
  pendingVersion: number | null;
  updatedAt: number;
}

export interface ImpressionCardVersion {
  id: number;
  cardId: number;
  version: number;
  summary: string;
  provenance: 'inference' | 'owner_fact' | string;
  status: 'active' | 'pending' | 'superseded' | string;
  createdAt: number;
  sourceRun: string | null;
}

export interface ImpressionCardEvidence {
  id: number;
  cardVersionId: number;
  conversation: string;
  scope: string;
  messageSeq: number | null;
  quote: string;
  ownerFact: boolean;
  supersededBy: number | null;
  createdAt: number;
}

export interface CardVersionWithEvidence {
  version: ImpressionCardVersion;
  evidence: ImpressionCardEvidence[];
}

export interface AffinityView {
  score: number;
  band: string;
  pinned: boolean;
  version: number;
  updatedAt: number;
}

export interface PersonCardSummary {
  personId: string;
  scope: string;
  activeVersion: number | null;
  pendingVersion: number | null;
  activeCount: number;
  pendingCount: number;
  versionCount: number;
  summary: string | null;
  provenance: string | null;
  updatedAt: number;
  affinity?: AffinityView;
}

export interface PersonCardDetailResponse {
  ok: boolean;
  readOnly?: boolean;
  card: ImpressionCard;
  active: CardVersionWithEvidence | null;
  pending: CardVersionWithEvidence | null;
  versions: CardVersionWithEvidence[];
  affinity?: AffinityView;
}

export interface MutateAffinityResponse {
  ok: boolean;
  person: string;
  scope: string;
  affinity: AffinityView;
}

export async function fetchMemoryPeople(
  scope?: string,
): Promise<{ ok: boolean; readOnly?: boolean; people: PersonCardSummary[] }> {
  const qs = scope ? `?scope=${encodeURIComponent(scope)}` : '';
  return apiRequest(`/api/memory/people${qs}`, { method: 'GET' });
}

export async function fetchMemoryPerson(
  person: string,
  scope: string,
): Promise<PersonCardDetailResponse> {
  const params = new URLSearchParams({ person, scope });
  return apiRequest(`/api/memory/person?${params.toString()}`, { method: 'GET' });
}

export async function approvePersonCard(
  person: string,
  scope: string,
  approve: boolean,
): Promise<PersonCardDetailResponse> {
  return apiRequest('/api/memory/person/approve', {
    method: 'POST',
    body: { person, scope, approve },
  });
}

export async function correctPersonCard(payload: {
  person: string;
  scope: string;
  oldLine?: string;
  newLine: string;
}): Promise<PersonCardDetailResponse> {
  return apiRequest('/api/memory/person/correct', {
    method: 'POST',
    body: payload,
  });
}

export async function mutatePersonAffinity(payload: {
  person: string;
  scope: string;
  action: 'set' | 'pin' | 'reset';
  score?: number;
  pinned?: boolean;
  expectedVersion?: number;
}): Promise<MutateAffinityResponse> {
  return apiRequest('/api/memory/person/affinity', {
    method: 'POST',
    body: payload,
  });
}

export type MigrationPhaseStatus =
  | 'pending'
  | 'in_progress'
  | 'completed'
  | 'skipped_unavailable';

export interface MigrationPhaseState {
  key: string;
  status: MigrationPhaseStatus | (string & {});
  lastId: number;
  backupPath: string | null;
  updatedAt: number;
}

export interface MigrationStatus {
  complete: boolean;
  backupPath: string | null;
  provenance: MigrationPhaseState;
  embeddings: MigrationPhaseState;
  initialCards: MigrationPhaseState;
}

export interface MemoryMigrationStatusResponse {
  ok: boolean;
  dbExists: boolean;
  status: MigrationStatus;
}

export interface MemoryMigrationRunResponse {
  ok: boolean;
  status: MigrationStatus;
}

let migrationRunInFlight: Promise<MemoryMigrationRunResponse> | null = null;
const migrationListeners = new Set<() => void>();

function notifyMigrationListeners(): void {
  for (const listener of migrationListeners) {
    listener();
  }
}

export function isMemoryMigrationRunning(): boolean {
  return migrationRunInFlight !== null;
}

export function subscribeMemoryMigrationRunning(listener: () => void): () => void {
  migrationListeners.add(listener);
  return () => {
    migrationListeners.delete(listener);
  };
}

export async function fetchMemoryMigration(): Promise<MemoryMigrationStatusResponse> {
  return apiRequest('/api/memory/migration', { method: 'GET' });
}

export function runMemoryMigration(
  maxSteps?: number,
): Promise<MemoryMigrationRunResponse> {
  if (migrationRunInFlight) {
    return migrationRunInFlight;
  }
  const promise = apiRequest<MemoryMigrationRunResponse>('/api/memory/migration/run', {
    method: 'POST',
    body: maxSteps !== undefined ? { maxSteps } : {},
  }).finally(() => {
    if (migrationRunInFlight === promise) {
      migrationRunInFlight = null;
      notifyMigrationListeners();
    }
  });
  migrationRunInFlight = promise;
  notifyMigrationListeners();
  return promise;
}
