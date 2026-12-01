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
  const tokens: ThemeTokens = {};
  for (const [, name, hex] of match![1].matchAll(/(--[a-z-]+):\s*(#[0-9A-Fa-f]{6})/g)) {
    tokens[name] = hex;
  }
  return tokens;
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

const CONTRAST_PAIRS: ReadonlyArray<readonly [string, string]> = [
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

describe('theme WCAG 2.1 AA token contrast', () => {
  it('light and dark themes maintain >= 4.5:1 contrast across core pairs', async () => {
    const indexCss = await loadIndexCss();
    const themes: ReadonlyArray<readonly [string, ThemeTokens]> = [
      ['light', parseThemeBlock(indexCss, /:root\s*\{([^}]*)\}/)],
      ['dark', parseThemeBlock(indexCss, /\.dark\s*\{([^}]*)\}/)],
    ];

    for (const [themeName, tokens] of themes) {
      for (const [fg, bg] of CONTRAST_PAIRS) {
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
});
