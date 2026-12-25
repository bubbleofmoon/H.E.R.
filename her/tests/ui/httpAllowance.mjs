export function normalizeHttpAllowanceRule(expectedStatuses, scope = null) {
  const statuses = new Set(expectedStatuses);
  if (scope === null) {
    return { statuses, methods: null, exactPaths: null, pathPrefixes: null };
  }
  if (typeof scope === 'string') {
    return { statuses, methods: null, exactPaths: null, pathPrefixes: [scope] };
  }
  if (Array.isArray(scope)) {
    return { statuses, methods: null, exactPaths: new Set(scope), pathPrefixes: null };
  }
  return {
    statuses,
    methods: scope.methods == null ? null : new Set(scope.methods),
    exactPaths: scope.exactPaths == null ? null : new Set(scope.exactPaths),
    pathPrefixes: scope.pathPrefixes == null ? null : [...scope.pathPrefixes],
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
