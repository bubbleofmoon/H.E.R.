import { describe, expect, it } from 'vitest';
import { LEGACY_REDIRECTS, NAV_ITEMS, pageForPath, sanitizeNextPath } from './navigation';

describe('sanitizeNextPath', () => {
  it('blocks protocol-relative, external URLs, empty inputs, and auth loop routes', () => {
    expect(sanitizeNextPath(null)).toBeNull();
    expect(sanitizeNextPath('')).toBeNull();
    expect(sanitizeNextPath('settings')).toBeNull();
    expect(sanitizeNextPath('//evil.com')).toBeNull();
    expect(sanitizeNextPath('//evil.com/settings')).toBeNull();
    expect(sanitizeNextPath('https://evil.com')).toBeNull();
    expect(sanitizeNextPath('https://evil.com/login')).toBeNull();
    expect(sanitizeNextPath('/login')).toBeNull();
    expect(sanitizeNextPath('/login?next=/')).toBeNull();
    expect(sanitizeNextPath('/setup')).toBeNull();
    expect(sanitizeNextPath('/setup?step=1')).toBeNull();
    expect(sanitizeNextPath('/settings/../login')).toBeNull();
    expect(sanitizeNextPath('/settings/%2e%2e/setup')).toBeNull();
    expect(sanitizeNextPath('/\\example.invalid/')).toBeNull();
  });

  it('preserves valid relative console paths with query parameters', () => {
    expect(sanitizeNextPath('/')).toBe('/');
    expect(sanitizeNextPath('/settings?tab=x')).toBe('/settings?tab=x');
    expect(sanitizeNextPath('/conversations?q=test#top')).toBe('/conversations?q=test#top');
  });
});

describe('LEGACY_REDIRECTS and pageForPath', () => {
  it('maps legacy routes to their current canonical destinations', () => {
    expect(LEGACY_REDIRECTS).toEqual({
      '/personas': '/persona',
      '/tasks': '/schedule',
      '/settings/conversations': '/conversations',
      '/settings/models': '/models',
    });
  });

  it('resolves canonical, legacy, auth, and unknown paths to the expected PageId', () => {
    expect(pageForPath('/')).toBe('overview');
    expect(pageForPath('/settings')).toBe('settings');
    expect(pageForPath('/login')).toBe('login');
    expect(pageForPath('/setup')).toBe('setup');

    expect(pageForPath('/personas')).toBe('persona');
    expect(pageForPath('/tasks')).toBe('schedule');
    expect(pageForPath('/settings/conversations')).toBe('conversations');
    expect(pageForPath('/settings/models')).toBe('models');

    expect(pageForPath('/nonexistent-route')).toBe('overview');
  });

  it('registers shipped persona suggestions and memory people tabs in NAV_ITEMS', () => {
    const persona = NAV_ITEMS.find((item) => item.id === 'persona');
    const memory = NAV_ITEMS.find((item) => item.id === 'memory');
    expect(persona?.tabs?.map((t) => t.id)).toEqual(['personas', 'suggestions', 'prompts']);
    expect(memory?.tabs?.map((t) => t.id)).toEqual(['library', 'people', 'slang', 'media']);
  });
});
