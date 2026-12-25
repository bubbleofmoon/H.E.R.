import { httpAllowanceMatches } from './httpAllowance.mjs';

const defaultClean = error => error instanceof Error ? error.message : String(error);

export function attachIssueWatchers(page, clean = defaultClean) {
  const issues = [];
  const allowedResponses = [];
  const onResponse = res => {
    const status = res.status();
    if (status < 400) return;
    let pathname = '';
    try {
      pathname = new URL(res.url()).pathname;
    } catch {
      pathname = res.url();
    }
    const rules = Array.isArray(page.__herAllowedHttpErrors) ? page.__herAllowedHttpErrors : [];
    if (httpAllowanceMatches(rules, status, pathname, res.request().method())) {
      allowedResponses.push({ status, pathname });
      return;
    }
    issues.push(`http ${status}: ${res.request().method()} ${pathname}`);
  };
  const onPageError = error => issues.push(`pageerror: ${clean(error)}`);
  const onConsole = message => {
    if (message.type() !== 'error') return;
    const text = message.text();
    if (page.__herAllowNetworkAborts && text === 'Failed to load resource: net::ERR_FAILED') return;
    const match = text.match(/^Failed to load resource: the server responded with a status of (\d{3})\b/);
    if (match) {
      let pathname = '';
      try { pathname = new URL(message.location().url).pathname; } catch { pathname = ''; }
      const index = allowedResponses.findIndex(item => item.status === Number(match[1])
        && (!pathname || item.pathname === pathname));
      if (index >= 0) {
        allowedResponses.splice(index, 1);
        return;
      }
    }
    issues.push(`console.error: ${text}`);
  };
  page.on('response', onResponse);
  page.on('pageerror', onPageError);
  page.on('console', onConsole);
  return {
    reset: async () => {
      // Retain delayed issues/CSP events emitted between checks so drain() cannot miss them.
      allowedResponses.length = 0;
    },
    drain: async () => {
      const csp = await page.evaluate(() => {
        const list = window.__herCspViolations ?? [];
        window.__herCspViolations = [];
        return list;
      }).catch(() => []);
      const startup = page.__herStartupIssues?.splice(0) ?? [];
      const out = [...startup, ...issues, ...csp.map(value => `csp: ${value}`)];
      issues.length = 0;
      allowedResponses.length = 0;
      return out;
    },
    detach: () => {
      page.off('response', onResponse);
      page.off('pageerror', onPageError);
      page.off('console', onConsole);
    },
  };
}
