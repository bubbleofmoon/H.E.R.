import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const SOURCE_RULES = [
  {
    rule: 'raw-palette',
    pattern:
      /(?<![a-z0-9-])(?:bg|text|border|ring|fill|stroke|divide|from|to|via|outline|decoration)-(?:slate|gray|zinc|neutral|stone|red|orange|amber|yellow|lime|green|emerald|teal|cyan|sky|blue|indigo|violet|purple|fuchsia|pink|rose)-\d{2,3}(?:\/\d+)?(?![a-z0-9-])/,
    message: (match) => `Raw Tailwind palette utility "${match}" is forbidden; use semantic tokens.`,
  },
  {
    rule: 'hardcoded-bw',
    pattern:
      /(?<![a-z0-9-])(?:bg|border|text|ring|fill|stroke|divide)-(?:black|white)(?:\/(?:\d+|\[[^\]]+\]))?(?![a-z0-9-])/,
    message: (match) =>
      `Hardcoded black/white utility "${match}" is forbidden; use bg-scrim, bg-surface, or text-fg-* tokens.`,
  },
  {
    rule: 'arbitrary-font-size',
    pattern: /(?<![a-z0-9-])text-\[\d+(?:\.\d+)?px\]/,
    message: (match) =>
      `Arbitrary pixel font size "${match}" is forbidden; use text-micro/compact/body/section/heading/title.`,
  },
  {
    rule: 'raw-z-index',
    pattern: /(?<![a-z0-9])(?:-?z-\d+|-?z-\[\d+\])(?![a-z0-9-])/,
    message: (match) =>
      `Raw numeric z-index utility "${match}" is forbidden; use z-sticky/drawer/nav/palette/modal/toast.`,
  },
  {
    rule: 'legacy-var-utility',
    pattern: /\[var\(--[a-z0-9-]+\)\]/,
    message: (match) =>
      `Bracketed CSS variable utility "${match}" is forbidden; use @theme inline semantic utilities.`,
  },
  {
    rule: 'retired-css-helper',
    pattern:
      /(?<![a-z0-9_-])(?:surface-canvas|surface-card|surface-subtle|text-primary|text-secondary|text-muted|accent-bg|accent-soft-bg|INPUT_CLASS)(?![a-z0-9_-])/,
    message: (match) => `Retired CSS helper/symbol "${match}" is forbidden.`,
  },
  {
    rule: 'focus-outline-none',
    pattern: /(?<![a-z0-9-])(?:(?:focus|focus-visible):)?outline-none(?![a-z0-9-])/,
    message: (match) => `${match} is forbidden; rely on global :focus-visible styles.`,
  },
  {
    rule: 'transition-colors-outline',
    pattern: /(?<![a-z0-9-])transition-colors(?![a-z0-9-])/,
    message: () =>
      'Tailwind v4 transition-colors transitions outline-color and delays :focus-visible; use transition-[color,background-color,border-color].',
  },
];

const INLINE_JSX_STYLE_RULE = {
  rule: 'inline-style',
  pattern: /(?<![A-Za-z0-9_.-])(?<!\b(?:const|let|var)\s+)style\s*=\s*\{/,
  message: () => 'Inline style={{...}} attribute is forbidden under strict CSP.',
};

const INLINE_HTML_STYLE_RULE = {
  rule: 'inline-style',
  pattern: /(?<![A-Za-z0-9_-])style\s*=/,
  message: () => 'Inline style= attribute is forbidden under strict CSP.',
};

const LEGACY_CSS_VARS = [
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

const LEGACY_CSS_VAR_REGEX = new RegExp(
  `(?<![a-z0-9-])(?:${LEGACY_CSS_VARS.join('|')})(?=\\s*[:),])`,
);

const RETIRED_CSS_ALWAYS_REGEX =
  /\.(?:surface-canvas|surface-card|surface-subtle|text-primary|text-secondary|text-muted|accent-bg|accent-soft-bg)(?![a-z0-9_-])/;

const RETIRED_CSS_OUTSIDE_FORCED_COLORS_REGEX =
  /\.(?:border-hairline|border-strong)(?![a-z0-9_-])/;

function collectLineRuleMatches(lines, rules, filePath) {
  const violations = [];
  for (let i = 0; i < lines.length; i += 1) {
    const lineText = lines[i];
    const line = i + 1;
    for (const { rule, pattern, message } of rules) {
      const globalRegex = new RegExp(pattern.source, 'g');
      for (const hit of lineText.matchAll(globalRegex)) {
        const match = hit[0];
        violations.push({
          file: filePath,
          line,
          rule,
          match,
          message: message(match),
        });
      }
    }
  }
  return violations;
}

function stripCssCommentsPreservingLines(content) {
  return content.replace(/\/\*[\s\S]*?\*\//g, (comment) =>
    comment.replace(/[^\r\n]/g, ' '),
  );
}

function stripJsCommentsPreservingLines(content) {
  let out = '';
  let i = 0;
  const n = content.length;
  while (i < n) {
    const ch = content[i];
    const next = content[i + 1];
    if (ch === "'" || ch === '"' || ch === '`') {
      const quote = ch;
      out += ch;
      i += 1;
      while (i < n) {
        const c = content[i];
        out += c;
        if (c === '\\' && i + 1 < n) {
          out += content[i + 1];
          i += 2;
          continue;
        }
        i += 1;
        if (c === quote) break;
      }
      continue;
    }
    if (ch === '/' && next === '/') {
      out += '  ';
      i += 2;
      while (i < n && content[i] !== '\r' && content[i] !== '\n') {
        out += ' ';
        i += 1;
      }
      continue;
    }
    if (ch === '/' && next === '*') {
      out += '  ';
      i += 2;
      while (i < n) {
        const c = content[i];
        if (c === '*' && content[i + 1] === '/') {
          out += '  ';
          i += 2;
          break;
        }
        out += c === '\r' || c === '\n' ? c : ' ';
        i += 1;
      }
      continue;
    }
    out += ch;
    i += 1;
  }
  return out;
}

function stripHtmlCommentsPreservingLines(content) {
  return content.replace(/<!--[\s\S]*?-->/g, (comment) =>
    comment.replace(/[^\r\n]/g, ' '),
  );
}

function collectMultilineRuleMatches(content, ruleDef, filePath) {
  const violations = [];
  const globalRegex = new RegExp(ruleDef.pattern.source, 'g');
  for (const hit of content.matchAll(globalRegex)) {
    const line = content.slice(0, hit.index ?? 0).split('\n').length;
    violations.push({
      file: filePath,
      line,
      rule: ruleDef.rule,
      match: hit[0],
      message: ruleDef.message(hit[0]),
    });
  }
  return violations;
}

function normalizeDisplayPath(filePath) {
  return filePath.replaceAll('\\', '/');
}

export function checkSourceContent(content, filePath) {
  const normalizedPath = normalizeDisplayPath(filePath);
  const lines = content.split(/\r?\n/);
  const violations = collectLineRuleMatches(lines, SOURCE_RULES, normalizedPath);
  const stripped = stripJsCommentsPreservingLines(content);
  violations.push(...collectMultilineRuleMatches(stripped, INLINE_JSX_STYLE_RULE, normalizedPath));
  return violations;
}

export function checkHtmlContent(content, filePath) {
  const normalizedPath = normalizeDisplayPath(filePath);
  const lines = content.split(/\r?\n/);
  const violations = collectLineRuleMatches(lines, SOURCE_RULES, normalizedPath);
  const stripped = stripHtmlCommentsPreservingLines(content);
  violations.push(...collectMultilineRuleMatches(stripped, INLINE_HTML_STYLE_RULE, normalizedPath));
  return violations;
}

export function checkCssContent(content, filePath) {
  const normalizedPath = normalizeDisplayPath(filePath);
  const stripped = stripCssCommentsPreservingLines(content);
  const lines = stripped.split(/\r?\n/);
  const violations = [];

  let braceDepth = 0;
  let forcedColorsDepth = null;
  let pendingForcedColors = false;

  for (let i = 0; i < lines.length; i += 1) {
    const lineText = lines[i];
    const line = i + 1;

    const forcedColorsHeaderCols = new Set();
    for (const hit of lineText.matchAll(/@media\s*\(\s*forced-colors\s*:\s*active\s*\)/g)) {
      if (typeof hit.index === 'number') {
        forcedColorsHeaderCols.add(hit.index);
      }
    }

    const inForcedColorsAtCol = new Array(lineText.length).fill(false);
    for (let col = 0; col < lineText.length; col += 1) {
      if (forcedColorsHeaderCols.has(col)) {
        pendingForcedColors = true;
      }
      const ch = lineText[col];
      if (ch === '{') {
        braceDepth += 1;
        if (pendingForcedColors) {
          forcedColorsDepth = braceDepth;
          pendingForcedColors = false;
        }
        inForcedColorsAtCol[col] = forcedColorsDepth !== null;
      } else if (ch === '}') {
        inForcedColorsAtCol[col] = forcedColorsDepth !== null;
        if (forcedColorsDepth !== null && braceDepth === forcedColorsDepth) {
          forcedColorsDepth = null;
        }
        braceDepth = Math.max(0, braceDepth - 1);
      } else {
        inForcedColorsAtCol[col] = forcedColorsDepth !== null;
      }
    }

    const varRegex = new RegExp(LEGACY_CSS_VAR_REGEX.source, 'g');
    for (const hit of lineText.matchAll(varRegex)) {
      const match = hit[0];
      violations.push({
        file: normalizedPath,
        line,
        rule: 'legacy-css-var',
        match,
        message: `Deprecated CSS variable alias "${match}" is forbidden; use --ds-* tokens.`,
      });
    }

    const alwaysRetiredRegex = new RegExp(RETIRED_CSS_ALWAYS_REGEX.source, 'g');
    for (const hit of lineText.matchAll(alwaysRetiredRegex)) {
      const match = hit[0];
      violations.push({
        file: normalizedPath,
        line,
        rule: 'retired-css-helper',
        match,
        message: `Retired CSS helper selector "${match}" is forbidden.`,
      });
    }

    const borderRetiredRegex = new RegExp(
      RETIRED_CSS_OUTSIDE_FORCED_COLORS_REGEX.source,
      'g',
    );
    for (const hit of lineText.matchAll(borderRetiredRegex)) {
      const hitIndex = hit.index ?? 0;
      if (inForcedColorsAtCol[hitIndex]) continue;
      const match = hit[0];
      violations.push({
        file: normalizedPath,
        line,
        rule: 'retired-css-helper',
        match,
        message: `Retired CSS helper selector "${match}" is forbidden outside @media (forced-colors: active).`,
      });
    }
  }

  return violations;
}

function collectFiles(srcDir, excludedTestDir, matcher) {
  const results = [];
  if (!fs.existsSync(srcDir)) return results;

  const walk = (dir) => {
    const entries = fs.readdirSync(dir, { withFileTypes: true }).sort((a, b) =>
      a.name.localeCompare(b.name),
    );
    for (const entry of entries) {
      const fullPath = path.join(dir, entry.name);
      if (entry.isDirectory()) {
        if (fullPath === excludedTestDir) continue;
        walk(fullPath);
        continue;
      }
      if (!entry.isFile()) continue;
      if (matcher(entry.name)) {
        results.push(fullPath);
      }
    }
  };

  walk(srcDir);
  return results;
}

export function checkDesignTokens(rootDir) {
  const violations = [];
  const srcDir = path.join(rootDir, 'src');
  const excludedTestDir = path.join(srcDir, 'test');

  for (const filePath of collectFiles(
    srcDir,
    excludedTestDir,
    (name) => /\.(ts|tsx)$/.test(name) && !/\.test\.(ts|tsx)$/.test(name),
  )) {
    const relPath = path.relative(rootDir, filePath);
    const content = fs.readFileSync(filePath, 'utf8');
    violations.push(...checkSourceContent(content, relPath));
  }

  for (const cssPath of collectFiles(
    srcDir,
    excludedTestDir,
    (name) => name.endsWith('.css'),
  )) {
    const relPath = normalizeDisplayPath(path.relative(rootDir, cssPath));
    const content = fs.readFileSync(cssPath, 'utf8');
    violations.push(...checkCssContent(content, relPath));
  }

  const indexHtmlPath = path.join(rootDir, 'index.html');
  if (fs.existsSync(indexHtmlPath)) {
    const content = fs.readFileSync(indexHtmlPath, 'utf8');
    violations.push(...checkHtmlContent(content, 'index.html'));
  }

  return { violations };
}

const isMain =
  typeof process.argv[1] === 'string' &&
  path.resolve(process.argv[1]) === fileURLToPath(import.meta.url);

if (isMain) {
  const uiRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
  const { violations } = checkDesignTokens(uiRoot);
  if (violations.length > 0) {
    for (const v of violations) {
      console.error(`${v.file}:${v.line} [${v.rule}] ${v.message}`);
    }
    process.exitCode = 1;
  } else {
    console.log('Design-token guardrail passed (0 violations).');
  }
}
