import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { afterEach, describe, expect, it } from 'vitest';
import {
  checkCssContent,
  checkDesignTokens,
  checkSourceContent,
} from './check-design-tokens.mjs';

const tempDirs = [];

function createTempUiRoot() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'her-ui-guardrail-'));
  tempDirs.push(dir);
  fs.mkdirSync(path.join(dir, 'src'), { recursive: true });
  return dir;
}

afterEach(() => {
  while (tempDirs.length > 0) {
    const dir = tempDirs.pop();
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

describe('checkSourceContent', () => {
  it('passes clean semantic design-system utilities and valid Tailwind border tokens', () => {
    const clean = `
      export function SampleCard() {
        return (
          <div className="bg-canvas text-fg border border-hairline shadow-control z-modal">
            <div className="bg-surface text-fg-secondary border-strong bg-scrim text-compact max-w-[440px]">
              <span className="bg-accent-soft text-accent-fg text-micro">Tag</span>
              <input className="focus-visible:border-accent-fg" />
            </div>
          </div>
        );
      }
    `;
    expect(checkSourceContent(clean, 'src/components/SampleCard.tsx')).toEqual([]);
  });

  it('flags raw Tailwind palette utilities (raw-palette)', () => {
    const bad = [
      'const a = "bg-blue-500 text-slate-700";',
      'const b = "border-emerald-300 ring-rose-500/40";',
      'const c = "fill-amber-400 stroke-indigo-600 divide-gray-200 selection:bg-blue-600/15";',
    ].join('\n');
    const violations = checkSourceContent(bad, 'src/pages/Demo.tsx');
    expect(violations.filter((v) => v.rule === 'raw-palette').length).toBeGreaterThanOrEqual(7);
    expect(violations[0]).toMatchObject({
      file: 'src/pages/Demo.tsx',
      line: 1,
      rule: 'raw-palette',
    });
  });

  it('flags hardcoded black/white utilities (hardcoded-bw)', () => {
    const bad = [
      '<div className="bg-black/50 text-white" />',
      '<div className="bg-white/80 bg-white border-white/10 border-black" />',
      '<div className="bg-black/[0.5] bg-white/[0.5] ring-white fill-black stroke-white/50 divide-black" />',
    ].join('\n');
    const violations = checkSourceContent(bad, 'src/components/Backdrop.tsx');
    const bw = violations.filter((v) => v.rule === 'hardcoded-bw');
    expect(bw).toHaveLength(12);
    expect(bw.map((v) => v.match)).toEqual(
      expect.arrayContaining(['bg-black/[0.5]', 'bg-white/[0.5]', 'ring-white', 'fill-black', 'stroke-white/50', 'divide-black']),
    );
  });

  it('flags arbitrary pixel font sizes (arbitrary-font-size)', () => {
    const bad = '<span className="text-[11px] md:text-[12.5px]">label</span>';
    const violations = checkSourceContent(bad, 'src/components/Badge.tsx');
    expect(violations.filter((v) => v.rule === 'arbitrary-font-size')).toHaveLength(2);
  });

  it('flags raw numeric z-index utilities (raw-z-index)', () => {
    const bad = '<div className="z-10 hover:-z-10 z-[999] -z-[10]" />';
    const violations = checkSourceContent(bad, 'src/components/Modal.tsx');
    const zHits = violations.filter((v) => v.rule === 'raw-z-index');
    expect(zHits).toHaveLength(4);
    expect(zHits.map((v) => v.match)).toContain('-z-[10]');
  });

  it('flags legacy bracketed CSS variable utilities (legacy-var-utility)', () => {
    const bad = '<div className="bg-[var(--bg-surface)] text-[var(--text-primary)] border-[var(--ds-border-hairline)]" />';
    const violations = checkSourceContent(bad, 'src/components/LegacyCard.tsx');
    expect(violations.filter((v) => v.rule === 'legacy-var-utility')).toHaveLength(3);
  });

  it('flags retired CSS helper names and INPUT_CLASS in TS/TSX without flagging border-hairline or border-strong', () => {
    const bad = [
      "import { INPUT_CLASS } from '../utils/herHelpers';",
      '<section className="surface-canvas surface-card surface-subtle border-hairline border-strong">',
      '  <p className="text-primary text-secondary text-muted" />',
      '  <button className="accent-bg accent-soft-bg" />',
      '</section>',
    ].join('\n');
    const violations = checkSourceContent(bad, 'src/pages/Retired.tsx');
    const retired = violations.filter((v) => v.rule === 'retired-css-helper');
    expect(retired).toHaveLength(9);
    expect(retired.map((v) => v.match)).not.toContain('border-hairline');
    expect(retired.map((v) => v.match)).not.toContain('border-strong');
  });

  it('flags outline-none, focus:outline-none, and focus-visible:outline-none (focus-outline-none)', () => {
    const bad = '<button className="focus:outline-none outline-none focus-visible:outline-none" />';
    const violations = checkSourceContent(bad, 'src/components/Button.tsx');
    expect(violations.filter((v) => v.rule === 'focus-outline-none')).toHaveLength(3);
  });

  it('flags transition-colors (transition-colors-outline) while allowing transition-[color,background-color,border-color]', () => {
    const bad = '<button className="transition-colors hover:bg-hover" />';
    const violations = checkSourceContent(bad, 'src/components/Button.tsx');
    expect(violations.filter((v) => v.rule === 'transition-colors-outline')).toHaveLength(1);

    const good =
      '<button className="transition-[color,background-color,border-color] hover:bg-hover" />';
    expect(checkSourceContent(good, 'src/components/Button.tsx')).toEqual([]);
  });

  it('flags inline style JSX attributes (inline-style)', () => {
    const bad = "<div style={{ color: 'red' }} />";
    const violations = checkSourceContent(bad, 'src/components/Inline.tsx');
    expect(violations).toEqual([
      expect.objectContaining({
        file: 'src/components/Inline.tsx',
        line: 1,
        rule: 'inline-style',
      }),
    ]);
  });

  it('flags multiline JSX style attributes and style after URLs while ignoring JS assignments, data-style, and comments', () => {
    const bad = [
      '<a href="https://example.com" style={{ color: "red" }}>link</a>',
      'const block = (',
      '  <div',
      '    style =',
      '    {{ margin: 0 }}',
      '  />',
      ');',
      'const ok1 = { color: "red" };',
      'const style = { color: "red" };',
      'const ok2 = <div data-style={style} />;',
      '// <div style={{ color: "red" }} />',
      '/* <div style={{ margin: 0 }} /> */',
    ].join('\n');
    const hits = checkSourceContent(bad, 'src/components/UrlAndMultiline.tsx').filter((v) => v.rule === 'inline-style');
    expect(hits.map((v) => v.line)).toEqual([1, 4]);
  });
});

describe('checkCssContent', () => {
  it('passes clean --ds-* tokens, @theme inline, animations, and forced-colors border-hairline/border-strong overrides', () => {
    const cleanCss = `
      :root {
        --ds-canvas: #F6F7F9;
        --ds-border-hairline: #E4E7EC;
        --ds-border-strong: #CBD2DE;
      }
      @theme inline {
        --color-hairline: var(--ds-border-hairline);
        --color-strong: var(--ds-border-strong);
      }
      .row-flash {
        animation: row-flash 2.2s ease-out forwards;
      }
      @media (forced-colors: active) {
        section,
        .border-hairline,
        .border-strong {
          border-color: ButtonText;
        }
      }
    `;
    expect(checkCssContent(cleanCss, 'src/index.css')).toEqual([]);
  });

  it('flags all 10 retired CSS helper selector definitions outside forced-colors and .surface-card anywhere', () => {
    const badCss = `
      @layer components {
        .surface-canvas { background-color: var(--ds-canvas); }
        .surface-card { background-color: var(--ds-surface); }
        .surface-subtle { background-color: var(--ds-subtle); }
        .border-hairline { border-color: var(--ds-border-hairline); }
        .border-strong { border-color: var(--ds-border-strong); }
        .text-primary { color: var(--ds-fg); }
        .text-secondary { color: var(--ds-fg-secondary); }
        .text-muted { color: var(--ds-fg-muted); }
        .accent-bg { background-color: var(--ds-accent-solid); }
        .accent-soft-bg { background-color: var(--ds-accent-soft); }
      }
      @media (forced-colors: active) {
        .surface-card { border-color: ButtonText; }
      }
    `;
    const violations = checkCssContent(badCss, 'src/index.css');
    const retired = violations.filter((v) => v.rule === 'retired-css-helper');
    expect(retired).toHaveLength(11);
  });

  it('flags trailing retired border helpers after a single-line @media (forced-colors: active) block', () => {
    const badCss =
      '@media (forced-colors: active) { .border-hairline { border-color: ButtonText; } } .border-hairline { color: red; }';
    const violations = checkCssContent(badCss, 'src/index.css');
    expect(violations).toEqual([
      expect.objectContaining({
        file: 'src/index.css',
        line: 1,
        rule: 'retired-css-helper',
        match: '.border-hairline',
      }),
    ]);
  });

  it('flags all 22 deprecated legacy CSS variable definitions (legacy-css-var)', () => {
    const legacyVars = [
      '--bg-canvas',
      '--bg-surface',
      '--bg-subtle',
      '--bg-hover',
      '--border-hairline',
      '--border-strong',
      '--text-primary',
      '--text-secondary',
      '--text-muted',
      '--accent',
      '--accent-hover',
      '--accent-soft',
      '--accent-solid',
      '--accent-solid-hover',
      '--accent-text',
      '--success',
      '--success-soft',
      '--warn',
      '--warn-soft',
      '--danger',
      '--danger-soft',
      '--danger-solid',
    ];
    const badCss = `:root {\n${legacyVars.map((name) => `  ${name}: #000000;`).join('\n')}\n}\n.ref { color: var(--bg-canvas); border-color: var(--border-strong, #fff); }`;
    const violations = checkCssContent(badCss, 'src/index.css');
    expect(violations.filter((v) => v.rule === 'legacy-css-var')).toHaveLength(legacyVars.length + 2);
  });
});

describe('checkDesignTokens', () => {
  it('scans src/**/*.{ts,tsx,css} (excluding test files) and index.html', () => {
    const root = createTempUiRoot();
    fs.mkdirSync(path.join(root, 'src', 'pages'), { recursive: true });
    fs.mkdirSync(path.join(root, 'src', 'test'), { recursive: true });

    fs.writeFileSync(
      path.join(root, 'index.html'),
      '<!doctype html><html><body class="bg-canvas text-fg"></body></html>\n',
      'utf8',
    );
    fs.writeFileSync(
      path.join(root, 'src', 'index.css'),
      ':root { --ds-canvas: #F6F7F9; }\n',
      'utf8',
    );
    fs.writeFileSync(
      path.join(root, 'src', 'pages', 'Home.tsx'),
      'export const Home = () => <div className="bg-surface text-fg border-hairline" />;\n',
      'utf8',
    );
    fs.writeFileSync(
      path.join(root, 'src', 'pages', 'Home.test.tsx'),
      'const ignored = "bg-blue-500 focus:outline-none";\n',
      'utf8',
    );
    fs.writeFileSync(
      path.join(root, 'src', 'test', 'setup.ts'),
      'const ignored = "bg-white text-[11px]";\n',
      'utf8',
    );

    expect(checkDesignTokens(root)).toEqual({ violations: [] });

    fs.writeFileSync(
      path.join(root, 'src', 'pages', 'extra.css'),
      '.bad { color: var(--text-primary); }\n',
      'utf8',
    );
    fs.writeFileSync(
      path.join(root, 'index.html'),
      '<!doctype html><html><body style="margin:0" class="selection:bg-blue-600/15"></body></html>\n',
      'utf8',
    );
    const result = checkDesignTokens(root);
    expect(result.violations.map((v) => v.rule).sort()).toEqual(['inline-style', 'legacy-css-var', 'raw-palette']);
  });
});
