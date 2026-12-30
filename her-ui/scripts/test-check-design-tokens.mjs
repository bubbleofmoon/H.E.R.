import assert from 'node:assert/strict';
import test from 'node:test';
import { checkHtmlContent, checkSourceContent } from './check-design-tokens.mjs';

test('checkSourceContent catches inline and multiline JSX style attributes', () => {
  const src = [
    'const a = <div style={{ color: "red" }} />;',
    'const b = (',
    '  <div',
    '    style =',
    '    {{ margin: 0 }}',
    '  />',
    ');',
  ].join('\n');
  const violations = checkSourceContent(src, 'src/sample.tsx').filter((v) => v.rule === 'inline-style');
  assert.deepEqual(violations.map((v) => v.line), [1, 4]);
});

test('checkSourceContent ignores JS assignments, hyphenated props, and comments', () => {
  const src = [
    'const style = { color: "red" };',
    'let style = { margin: 0 };',
    'var style = { padding: 0 };',
    'const ok = <div data-style={style} />;',
    '// <div style={{ color: "red" }} />',
    '/* <div style={{ margin: 0 }} /> */',
  ].join('\n');
  const violations = checkSourceContent(src, 'src/clean.tsx').filter((v) => v.rule === 'inline-style');
  assert.deepEqual(violations, []);
});

test('checkHtmlContent catches multiline style attributes and ignores hyphenated attrs and comments', () => {
  const html = [
    '<div data-style="ok"></div>',
    '<!-- <div style="color:red"></div> -->',
    '<div',
    '  style',
    '  ="color:red"',
    '></div>',
  ].join('\n');
  const violations = checkHtmlContent(html, 'index.html').filter((v) => v.rule === 'inline-style');
  assert.deepEqual(violations.map((v) => v.line), [4]);
});
