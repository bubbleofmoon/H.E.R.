import { describe, expect, it } from 'vitest';

type ThemeTokens = Record<string, string>;

async function loadIndexCss(): Promise<string> {
  const fsMod: string = 'node:fs';
  const pathMod: string = 'node:path';
  const fs = (await import(/* @vite-ignore */ fsMod)) as {
    readFileSync(filePath: string, encoding: 'utf8'): string;
  };
  const path = (await import(/* @vite-ignore */ pathMod)) as {
    resolve(...parts: string[]): string;
  };
  const metaDir = (import.meta as { dirname?: string }).dirname;
  const target =
    typeof metaDir === 'string'
      ? path.resolve(metaDir, 'index.css')
      : path.resolve('src', 'index.css');
  return fs.readFileSync(target, 'utf8');
}

function parseThemeBlock(css: string, selectorPattern: RegExp): ThemeTokens {
  const match = css.match(selectorPattern);
  expect(match, `Missing theme block for ${selectorPattern.source}`).not.toBeNull();
  const rawTokens: ThemeTokens = {};
  for (const [, name, value] of match![1].matchAll(
    /(--[a-z0-9-]+):\s*(#[0-9A-Fa-f]{6}|var\(--[a-z0-9-]+\))/g,
  )) {
    rawTokens[name] = value;
  }

  const resolved: ThemeTokens = {};
  const resolveToken = (name: string, seen = new Set<string>()): string | undefined => {
    if (resolved[name]) return resolved[name];
    const value = rawTokens[name];
    if (!value) return undefined;
    if (value.startsWith('#')) {
      resolved[name] = value;
      return value;
    }
    const varMatch = value.match(/^var\((--[a-z0-9-]+)\)$/);
    if (!varMatch) return undefined;
    const target = varMatch[1];
    if (seen.has(target)) return undefined;
    seen.add(target);
    const targetHex = resolveToken(target, seen);
    if (targetHex) {
      resolved[name] = targetHex;
    }
    return targetHex;
  };

  for (const name of Object.keys(rawTokens)) {
    resolveToken(name);
  }
  return resolved;
}

function relativeLuminance(hex: string): number {
  const channels = [1, 3, 5].map((offset) => {
    const channel = parseInt(hex.slice(offset, offset + 2), 16) / 255;
    return channel <= 0.03928 ? channel / 12.92 : ((channel + 0.055) / 1.055) ** 2.4;
  });
  return 0.2126 * channels[0] + 0.7152 * channels[1] + 0.0722 * channels[2];
}

function contrastRatio(fgHex: string, bgHex: string): number {
  const l1 = relativeLuminance(fgHex);
  const l2 = relativeLuminance(bgHex);
  return (Math.max(l1, l2) + 0.05) / (Math.min(l1, l2) + 0.05);
}

const LEGACY_CONTRAST_PAIRS: ReadonlyArray<readonly [string, string]> = [
  ['--text-primary', '--bg-canvas'],
  ['--text-primary', '--bg-surface'],
  ['--text-primary', '--bg-subtle'],
  ['--text-primary', '--bg-hover'],
  ['--text-secondary', '--bg-canvas'],
  ['--text-secondary', '--bg-surface'],
  ['--text-secondary', '--bg-subtle'],
  ['--text-muted', '--bg-canvas'],
  ['--text-muted', '--bg-surface'],
  ['--text-muted', '--bg-subtle'],
  ['--accent', '--bg-surface'],
  ['--accent', '--bg-subtle'],
  ['--accent', '--accent-soft'],
  ['--accent-text', '--accent-solid'],
  ['--accent-text', '--accent-solid-hover'],
  ['--accent-text', '--danger-solid'],
  ['--success', '--bg-surface'],
  ['--success', '--success-soft'],
  ['--warn', '--bg-surface'],
  ['--warn', '--warn-soft'],
  ['--danger', '--bg-surface'],
  ['--danger', '--danger-soft'],
];

const DS_CONTRAST_PAIRS: ReadonlyArray<readonly [string, string]> = [
  ['--ds-fg', '--ds-canvas'],
  ['--ds-fg', '--ds-surface'],
  ['--ds-fg', '--ds-subtle'],
  ['--ds-fg', '--ds-hover'],
  ['--ds-fg', '--ds-active'],
  ['--ds-fg', '--ds-overlay'],
  ['--ds-fg-secondary', '--ds-canvas'],
  ['--ds-fg-secondary', '--ds-surface'],
  ['--ds-fg-secondary', '--ds-subtle'],
  ['--ds-fg-secondary', '--ds-hover'],
  ['--ds-fg-secondary', '--ds-active'],
  ['--ds-fg-secondary', '--ds-overlay'],
  ['--ds-fg-muted', '--ds-canvas'],
  ['--ds-fg-muted', '--ds-surface'],
  ['--ds-fg-muted', '--ds-subtle'],
  ['--ds-fg-muted', '--ds-hover'],
  ['--ds-fg-muted', '--ds-active'],
  ['--ds-fg-muted', '--ds-overlay'],
  ['--ds-accent-fg', '--ds-surface'],
  ['--ds-accent-fg', '--ds-subtle'],
  ['--ds-accent-fg', '--ds-accent-soft'],
  ['--ds-accent-hover', '--ds-surface'],
  ['--ds-accent-hover', '--ds-subtle'],
  ['--ds-accent-hover', '--ds-accent-soft'],
  ['--ds-success-fg', '--ds-surface'],
  ['--ds-success-fg', '--ds-subtle'],
  ['--ds-success-fg', '--ds-success-soft'],
  ['--ds-warn-fg', '--ds-surface'],
  ['--ds-warn-fg', '--ds-subtle'],
  ['--ds-warn-fg', '--ds-warn-soft'],
  ['--ds-danger-fg', '--ds-surface'],
  ['--ds-danger-fg', '--ds-subtle'],
  ['--ds-danger-fg', '--ds-danger-soft'],
  ['--ds-fg-on-accent', '--ds-accent-solid'],
  ['--ds-fg-on-accent', '--ds-accent-solid-hover'],
  ['--ds-fg-on-danger', '--ds-danger-solid'],
  ['--ds-fg-on-danger', '--ds-danger-solid-hover'],
];

describe('theme WCAG 2.1 AA token contrast', () => {
  it('light and dark themes maintain >= 4.5:1 contrast across legacy pairs', async () => {
    const indexCss = await loadIndexCss();
    const themes: ReadonlyArray<readonly [string, ThemeTokens]> = [
      ['light', parseThemeBlock(indexCss, /:root\s*\{([^}]*)\}/)],
      ['dark', parseThemeBlock(indexCss, /\.dark\s*\{([^}]*)\}/)],
    ];

    for (const [themeName, tokens] of themes) {
      for (const [fg, bg] of LEGACY_CONTRAST_PAIRS) {
        expect(tokens[fg], `${themeName} missing token ${fg}`).toBeDefined();
        expect(tokens[bg], `${themeName} missing token ${bg}`).toBeDefined();
        const ratio = contrastRatio(tokens[fg], tokens[bg]);
        expect(
          ratio,
          `${themeName} contrast for ${fg} (${tokens[fg]}) on ${bg} (${tokens[bg]})`,
        ).toBeGreaterThanOrEqual(4.5);
      }
    }
  });

  it('light and dark themes define --ds-* tokens with >= 4.5:1 contrast across all pairs', async () => {
    const indexCss = await loadIndexCss();
    const themes: ReadonlyArray<readonly [string, ThemeTokens]> = [
      ['light', parseThemeBlock(indexCss, /:root\s*\{([^}]*)\}/)],
      ['dark', parseThemeBlock(indexCss, /\.dark\s*\{([^}]*)\}/)],
    ];

    for (const [themeName, tokens] of themes) {
      for (const [fg, bg] of DS_CONTRAST_PAIRS) {
        expect(tokens[fg], `${themeName} missing token ${fg}`).toBeDefined();
        expect(tokens[bg], `${themeName} missing token ${bg}`).toBeDefined();
        const ratio = contrastRatio(tokens[fg], tokens[bg]);
        expect(
          ratio,
          `${themeName} contrast for ${fg} (${tokens[fg]}) on ${bg} (${tokens[bg]})`,
        ).toBeGreaterThanOrEqual(4.5);
      }
    }
  });

  it('enforces strict text luminance hierarchy in light and dark themes', async () => {
    const indexCss = await loadIndexCss();
    const light = parseThemeBlock(indexCss, /:root\s*\{([^}]*)\}/);
    const dark = parseThemeBlock(indexCss, /\.dark\s*\{([^}]*)\}/);

    expect(light['--ds-fg']).toBeDefined();
    expect(light['--ds-fg-secondary']).toBeDefined();
    expect(light['--ds-fg-muted']).toBeDefined();
    expect(relativeLuminance(light['--ds-fg'])).toBeLessThan(
      relativeLuminance(light['--ds-fg-secondary']),
    );
    expect(relativeLuminance(light['--ds-fg-secondary'])).toBeLessThan(
      relativeLuminance(light['--ds-fg-muted']),
    );

    expect(dark['--ds-fg']).toBeDefined();
    expect(dark['--ds-fg-secondary']).toBeDefined();
    expect(dark['--ds-fg-muted']).toBeDefined();
    expect(relativeLuminance(dark['--ds-fg'])).toBeGreaterThan(
      relativeLuminance(dark['--ds-fg-secondary']),
    );
    expect(relativeLuminance(dark['--ds-fg-secondary'])).toBeGreaterThan(
      relativeLuminance(dark['--ds-fg-muted']),
    );
  });
});
