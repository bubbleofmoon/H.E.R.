import fs from 'node:fs/promises';
import path from 'node:path';

const escape = value => String(value).replace(/[&<>"']/g,
  character => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' })[character]);

export async function writeReport(directory, report) {
  await fs.writeFile(path.join(directory, 'report.json'), JSON.stringify(report, null, 2) + '\n');
  const screenshot = ({ browser, size, route, theme, hasDarkStyles, status, file, detail }) => {
    const title = [browser, size, route, theme].filter(Boolean).join(' · ');
    const darkStyles = typeof hasDarkStyles === 'boolean' ? (hasDarkStyles ? 'Defines dark styles' : 'No dark styles') : '';
    const caption = [title, status, darkStyles].filter(Boolean).join(' · ');
    return `<figure><figcaption>${escape(caption)}</figcaption>${file
      ? `<a href="${escape(file)}"><img loading="lazy" alt="${escape(title)}" src="${escape(file)}"></a>`
      : ''}${detail ? `<p>${escape(detail)}</p>` : ''}</figure>`;
  };
  const row = result => `<tr><th scope="row">${escape(result.id)}<br>${escape(result.label)}</th>
    <td>${escape(result.area)} / ${escape(result.section)}</td><td>${escape(result.status)}</td><td>${result.detail
      ? escape(result.detail) : `<ul>${result.checks
      .map(check => {
        const kind = check.kind === check.status ? undefined : check.kind;
        return `<li>${escape([check.source, check.browser, check.size, kind, check.status, check.detail].filter(Boolean).join(' · '))}</li>`;
      })
      .join('')}</ul>`}</td></tr>`;
  const a11yScans = report.a11y?.scans ?? [];
  const a11yFindings = report.a11y?.findings ?? [];
  const a11yPassed = a11yScans.filter(scan => scan.status === 'pass').length;
  const a11yCounts = a11yScans.length
    ? `${a11yPassed}/${a11yScans.length} a11y scans pass (${a11yFindings.length} findings)`
    : 'a11y skipped';
  const faults = report.faults ?? [];
  const faultsPassed = faults.filter(item => item.status === 'pass').length;
  const faultCounts = faults.length
    ? `${faultsPassed}/${faults.length} fault/ergonomics pass`
    : 'faults skipped';
  const a11yScanRow = scan => `<tr><td>${escape(scan.route)}</td><td>${escape(scan.theme)}</td><td>${escape(scan.size)}</td>
    <td>${escape(scan.status)}</td><td>${escape(scan.blockingCount)}</td><td>${escape(scan.findingCount)}</td>
    <td>${scan.detail ? escape(scan.detail) : '—'}</td></tr>`;
  const a11yFindingRow = f => `<tr><td>${escape(f.route)}</td><td>${escape(f.theme)}</td><td>${escape(f.impact)}</td>
    <td><code>${escape(f.id)}</code></td><td>${escape(f.description)}</td>
    <td><ul>${(f.nodes ?? []).map(n => `<li><code>${escape(n)}</code></li>`).join('')}</ul></td></tr>`;
  const faultRow = item => `<tr><th scope="row"><code>${escape(item.id)}</code></th>
    <td>${escape(item.label)}</td><td>${escape(item.status)}</td><td>${item.detail ? escape(item.detail) : '—'}</td></tr>`;
  const counts = Object.entries(Object.groupBy(report.functions, result => result.status))
    .map(([status, rows]) => `${rows.length} ${status}`).join(' · ');
  const html = `<!doctype html>
<html lang="en"><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">
<title>HER console UI report</title>
<style>
body{font:16px system-ui;margin:24px;background:#f6f7f9;color:#172234}
.grid{display:grid;grid-template-columns:repeat(auto-fit,minmax(min(100%,260px),1fr));gap:12px}
figure{margin:0;border:1px solid #cbd2dd;background:white;padding:8px;overflow-wrap:anywhere}
img{display:block;width:100%;height:auto;margin-top:8px}
table{border-collapse:collapse;width:100%;text-align:left;background:white}
th,td{border:1px solid #cbd2dd;padding:8px;vertical-align:top;overflow-wrap:anywhere}
ul{margin:0;padding-left:1.25em}
</style>
<h1>HER console UI report</h1>
<p>${escape(report.commit)} · ${escape(report.platform)} · ${escape(counts)} · ${escape(a11yCounts)} · ${escape(faultCounts)}</p>
<p>${escape(Object.entries(report.browsers).map(([name, version]) => `${name} ${version}`).join(' · '))}</p>
<p><a href="report.json">JSON report</a> · <a href="#a11y">Accessibility</a> · <a href="#faults">Faults &amp; Ergonomics</a> · <a href="#functions">Function walk</a></p>
<ul>${report.errors.map(error => `<li>${escape(error)}</li>`).join('')}</ul>
<h2>Screenshots</h2><div class="grid">${report.screenshots.map(screenshot).join('')}</div>
<h2 id="a11y">Accessibility Summary (WCAG 2.1 AA)</h2>
${a11yScans.length ? `<table>
<thead><tr><th>Route</th><th>Theme</th><th>Viewport</th><th>Status</th><th>Blocking</th><th>Findings</th><th>Detail</th></tr></thead>
<tbody>${a11yScans.map(a11yScanRow).join('')}</tbody></table>` : '<p>Accessibility scans run on Linux Chromium only.</p>'}
${a11yFindings.length ? `<h3>WCAG 2.1 AA Findings</h3><table>
<thead><tr><th>Route</th><th>Theme</th><th>Impact</th><th>Rule ID</th><th>Description</th><th>Target Nodes</th></tr></thead>
<tbody>${a11yFindings.map(a11yFindingRow).join('')}</tbody></table>` : (a11yScans.length ? '<p>0 WCAG 2.1 AA findings recorded.</p>' : '')}
<h2 id="faults">Fault-Injection &amp; Ergonomics</h2>
${faults.length ? `<table>
<thead><tr><th>Check ID</th><th>Scenario / Assertion</th><th>Status</th><th>Detail</th></tr></thead>
<tbody>${faults.map(faultRow).join('')}</tbody></table>` : '<p>Fault-injection and ergonomics checks run on Linux Chromium only.</p>'}
<h2 id="functions">Function walk</h2><table>
<thead><tr><th>Function</th><th>Shell placement</th><th>Result</th><th>Checks</th></tr></thead>
<tbody>${report.functions.map(row).join('')}</tbody></table></html>
`;
  await fs.writeFile(path.join(directory, 'index.html'), html);
}
