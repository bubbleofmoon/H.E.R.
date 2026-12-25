export function normalizeHttpAllowanceRule(expectedStatuses, scope = null) {
  const statuses = new Set(expectedStatuses);
  if (scope === null) {
    return { statuses, methods: null, exactPaths: null, pathPrefixes: null };
  }
  if (typeof scope === 'string') {
    if (!scope) throw new TypeError('invalid HTTP allowance path prefix');
    return { statuses, methods: null, exactPaths: null, pathPrefixes: [scope] };
  }
  if (Array.isArray(scope)) {
    if (scope.some(item => typeof item !== 'string' || !item)) {
      throw new TypeError('invalid HTTP allowance exact path');
    }
    return { statuses, methods: null, exactPaths: new Set(scope), pathPrefixes: null };
  }
  if (!scope || typeof scope !== 'object') throw new TypeError('invalid HTTP allowance scope');
  const allowed = new Set(['methods', 'exactPaths', 'pathPrefixes']);
  if (Object.keys(scope).length === 0 || Object.keys(scope).some(key => !allowed.has(key))) {
    throw new TypeError('invalid HTTP allowance scope');
  }
  const list = (key) => {
    if (!Object.hasOwn(scope, key)) return null;
    const value = scope[key];
    if (!Array.isArray(value) || value.some(item => typeof item !== 'string' || !item)) {
      throw new TypeError(`invalid HTTP allowance ${key}`);
    }
    return value;
  };
  const methods = list('methods');
  const exactPaths = list('exactPaths');
  const pathPrefixes = list('pathPrefixes');
  return {
    statuses,
    methods: methods == null ? null : new Set(methods),
    exactPaths: exactPaths == null ? null : new Set(exactPaths),
    pathPrefixes: pathPrefixes == null ? null : [...pathPrefixes],
  };
}

export function httpAllowanceMatches(rules, status, pathname, method) {
  if (!Array.isArray(rules)) return false;
  return rules.some(rule => rule.statuses.has(status)
    && (rule.methods === null || rule.methods.has(method))
    && ((rule.pathPrefixes === null && rule.exactPaths === null)
      || rule.pathPrefixes?.some(prefix => pathname.startsWith(prefix))
      || rule.exactPaths?.has(pathname)));
}
