import { apiRequest } from './client';

export interface SocialV1Config {
  enabled: boolean;
  triggerProbability: number;
  contextWindow: number;
  activeCheckMinMs: number;
  activeCheckMaxMs: number;
  activeReplyDelayMinMs: number;
  activeReplyDelayMaxMs: number;
  activeDurationEnabled: boolean;
  activeDurationMinMs: number;
  activeDurationMaxMs: number;
  idleWindowMs: number;
  idleRetryProbability: number;
  idleRetryWaitMs: number;
  proactiveEnabled: boolean;
  proactiveIdleThresholdMs: number;
  proactiveCheckMinMs: number;
  proactiveCheckMaxMs: number;
  proactiveProbability: number;
  skipProbability: number;
  surrenderProbability: number;
  maxReplyChars: number;
  mustReplyKeywords: string[];
  burstEnabled: boolean;
  burstIntervalMinMs: number;
  burstIntervalMaxMs: number;
  longGapProbability: number;
  longGapMinMs: number;
  longGapMaxMs: number;
}

export interface SocialV1Snapshot {
  config: SocialV1Config;
  pendingSummaries: Record<string, number>;
  states: Record<string, { phase?: string }>;
}

export async function fetchSocialV1(): Promise<SocialV1Snapshot> {
  return apiRequest<SocialV1Snapshot>('/api/social', { method: 'GET' });
}

export async function saveSocialV1(
  config: Partial<SocialV1Config>,
): Promise<{ ok: boolean; config: SocialV1Config }> {
  return apiRequest<{ ok: boolean; config: SocialV1Config }>('/api/social', {
    method: 'POST',
    body: config,
  });
}

export async function flushSocialV1(key?: string): Promise<{ ok: boolean }> {
  return apiRequest<{ ok: boolean }>('/api/social/flush', {
    method: 'POST',
    body: key ? { key } : {},
  });
}

export async function setSocialV1Phase(
  key: string,
  phase: 'active' | 'idle',
): Promise<{ ok: boolean; key: string; phase: string }> {
  return apiRequest<{ ok: boolean; key: string; phase: string }>('/api/social/state', {
    method: 'POST',
    body: { key, phase },
  });
}
