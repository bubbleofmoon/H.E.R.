import type { SettingItemView } from '../api/client';

export const SAFE_INTEGER_MAX = 9_007_199_254_740_991n;
const I64_MAX = 9_223_372_036_854_775_807n;
const DEFAULT_MAX_ROUTES = 8;
const ROUTE_ID_MAX_CHARS = 64;
const MODEL_ID_MAX_CHARS = 200;
const MAX_OUTPUT_TOKENS = 524_288;
const DEFAULT_ID_LIST_MAX = 10_000;
const PASSWORD_MIN_BYTES = 8;
const PASSWORD_MAX_BYTES = 4096;

const REASONING_EFFORT_KEYWORDS = new Set([
  'zero',
  'none',
  'minimal',
  'low',
  'medium',
  'high',
  'xhigh',
  'max',
]);

export function unicodeScalarLength(value: string): number {
  return Array.from(value).length;
}

export function utf8ByteLength(value: string): number {
  return new TextEncoder().encode(value).length;
}

function hasControlChar(value: string, allowNewlineAndTab = false): boolean {
  for (const ch of value) {
    const code = ch.codePointAt(0) ?? 0;
    if (allowNewlineAndTab && (ch === '\n' || ch === '\t')) {
      continue;
    }
    if (code <= 0x1f || (code >= 0x7f && code <= 0x9f)) {
      return true;
    }
  }
  return false;
}

export function containsRedactedMarker(value: unknown): boolean {
  if (typeof value === 'string') {
    return value.includes('[REDACTED]');
  }
  if (Array.isArray(value)) {
    return value.some(containsRedactedMarker);
  }
  if (value && typeof value === 'object') {
    return Object.values(value as Record<string, unknown>).some(containsRedactedMarker);
  }
  return false;
}

export function isPositiveCanonicalInt(token: string, maxBigInt = SAFE_INTEGER_MAX): boolean {
  if (!/^[1-9][0-9]*$/.test(token)) {
    return false;
  }
  try {
    return BigInt(token) <= maxBigInt;
  } catch {
    return false;
  }
}

export function parseSafePositiveIntToken(token: string): number | null {
  if (!isPositiveCanonicalInt(token, SAFE_INTEGER_MAX)) return null;
  return Number(token);
}

function parseFiniteNumberDraft(raw: unknown): number | null {
  if (typeof raw === 'number') {
    return Number.isFinite(raw) ? raw : null;
  }
  if (typeof raw === 'string') {
    const trimmed = raw.trim();
    if (!trimmed) return null;
    const n = Number(trimmed);
    return Number.isFinite(n) ? n : null;
  }
  return null;
}

function validateNumericBounds(
  value: unknown,
  opts: { integer: boolean; min?: number; max?: number; kindLabel: string },
): string | null {
  const n = parseFiniteNumberDraft(value);
  if (n === null) {
    return opts.integer ? '请输入有效的整数' : '请输入有效的数字';
  }
  if (opts.integer && !Number.isInteger(n)) {
    return '请输入整数（不能包含小数）';
  }
  const { min, max } = opts;
  const strictPositive = typeof min === 'number' && min > 0 && min < 1e-12;
  if (typeof min === 'number' && n < min) {
    if (strictPositive) {
      return typeof max === 'number'
        ? `数值必须大于 0 且不超过 ${max}`
        : '数值必须大于 0';
    }
    return typeof max === 'number'
      ? `${opts.kindLabel}必须在 ${min} 到 ${max} 之间`
      : `${opts.kindLabel}不能小于 ${min}`;
  }
  if (typeof max === 'number' && n > max) {
    if (strictPositive) {
      return `数值必须大于 0 且不超过 ${max}`;
    }
    return typeof min === 'number'
      ? `${opts.kindLabel}必须在 ${min} 到 ${max} 之间`
      : `${opts.kindLabel}不能大于 ${max}`;
  }
  return null;
}

export function isValidRouteId(id: string, maxChars = ROUTE_ID_MAX_CHARS): boolean {
  return (
    id.length >= 1 &&
    id.length <= maxChars &&
    id !== 'default' &&
    /^[A-Za-z0-9._-]+$/.test(id)
  );
}

function isValidModelId(raw: string, maxChars = MODEL_ID_MAX_CHARS): boolean {
  const trimmed = raw.trim();
  const len = unicodeScalarLength(trimmed);
  return len >= 1 && len <= maxChars && !hasControlChar(trimmed, false);
}

function validateRouteList(item: SettingItemView, draftValue: unknown): string | null {
  let resolved: unknown = draftValue;
  if (typeof draftValue === 'string') {
    const text = draftValue.trim();
    if (!text) {
      return '请填写完整的路由 JSON 数组（如需清空请使用恢复默认）';
    }
    try {
      resolved = JSON.parse(text);
    } catch {
      return '路由配置必须是合法的 JSON 数组';
    }
  }
  if (!Array.isArray(resolved)) {
    return '路由配置顶层必须是 JSON 数组 [...]';
  }
  if (containsRedactedMarker(resolved)) {
    return '不能提交包含 [REDACTED] 脱敏占位符的路由配置，请填写完整数组';
  }
  const maxItems = typeof item.kind.maxItems === 'number' ? item.kind.maxItems : DEFAULT_MAX_ROUTES;
  if (resolved.length < 1 || resolved.length > maxItems) {
    return `路由列表必须包含 1 到 ${maxItems} 条路由`;
  }
  const seenIds = new Set<string>();
  for (let i = 0; i < resolved.length; i += 1) {
    const entry = resolved[i];
    const index = i + 1;
    if (!entry || typeof entry !== 'object' || Array.isArray(entry)) {
      return `第 ${index} 条路由必须是 JSON 对象`;
    }
    const record = entry as Record<string, unknown>;
    if (typeof record.id !== 'string' || !isValidRouteId(record.id)) {
      return `第 ${index} 条路由的 id 无效（1–${ROUTE_ID_MAX_CHARS} 个英文字母/数字/._-，且不能为 default）`;
    }
    if (seenIds.has(record.id)) {
      return `第 ${index} 条路由的 id（${record.id}）与前面重复`;
    }
    seenIds.add(record.id);
    if (typeof record.model !== 'string' || !isValidModelId(record.model)) {
      return `第 ${index} 条路由的 model 必须为 1–${MODEL_ID_MAX_CHARS} 个非控制字符`;
    }
    if (record.protocol != null && record.protocol !== 'chat_completions' && record.protocol !== 'responses') {
      return '第 ' + index + ' 条路由的 protocol 必须是 chat_completions 或 responses';
    }
    if (record.search != null && record.search !== 'native' && record.search !== 'managed' && record.search !== 'off') {
      return '第 ' + index + ' 条路由的 search 必须是 native、managed 或 off';
    }
    if (record.search === 'native' && record.protocol !== 'responses') {
      return '第 ' + index + ' 条路由的 Native 检索需要 Responses 协议';
    }
    if (
      record.maxInputTokens != null &&
      (typeof record.maxInputTokens !== 'number' ||
        !Number.isInteger(record.maxInputTokens) ||
        record.maxInputTokens < 1 ||
        record.maxInputTokens > 10_000_000)
    ) {
      return '第 ' + index + ' 条路由的 maxInputTokens 必须是 1 到 10,000,000 的整数';
    }
    if (record.reasoningEffort !== undefined && record.reasoningEffort !== null) {
      if (
        typeof record.reasoningEffort !== 'string' ||
        !REASONING_EFFORT_KEYWORDS.has(record.reasoningEffort)
      ) {
        return `第 ${index} 条路由的 reasoningEffort 无效（可选 zero/none/minimal/low/medium/high/xhigh/max）`;
      }
    }
    if (record.maxOutputTokens !== undefined && record.maxOutputTokens !== null) {
      if (
        typeof record.maxOutputTokens !== 'number' ||
        !Number.isInteger(record.maxOutputTokens) ||
        record.maxOutputTokens < 1 ||
        record.maxOutputTokens > MAX_OUTPUT_TOKENS
      ) {
        return `第 ${index} 条路由的 maxOutputTokens 必须是 1 到 ${MAX_OUTPUT_TOKENS} 的整数`;
      }
    }
    if (record.retry429 !== undefined && record.retry429 !== null) {
      if (typeof record.retry429 !== 'boolean') {
        return `第 ${index} 条路由的 retry429 必须是布尔值（true/false）`;
      }
    }
  }
  return null;
}

function isLoopbackIpv4Host(host: string): boolean {
  const parts = host.split('.');
  if (parts.length !== 4) return false;
  const nums: number[] = [];
  for (const part of parts) {
    if (!/^(?:0|[1-9][0-9]{0,2})$/.test(part)) return false;
    const val = Number(part);
    if (val > 255) return false;
    nums.push(val);
  }
  return nums[0] === 127;
}

function validateModelEndpoint(item: SettingItemView, draftValue: unknown): string | null {
  if (draftValue === null || draftValue === undefined || draftValue === '') {
    return null;
  }
  if (typeof draftValue !== 'string') {
    return '模型接口地址必须是 URL 字符串';
  }
  if (draftValue.trim() !== draftValue) {
    return '接口地址首尾不能包含空白字符';
  }
  if (
    hasControlChar(draftValue, false) ||
    /\s/.test(draftValue) ||
    draftValue.includes('\\')
  ) {
    return '接口地址不能包含空白、控制字符或反斜杠';
  }
  if (typeof item.kind.maxChars === 'number' && unicodeScalarLength(draftValue) > item.kind.maxChars) {
    return `接口地址长度不能超过 ${item.kind.maxChars} 个字符`;
  }
  const isHttp = draftValue.startsWith('http://');
  const isHttps = draftValue.startsWith('https://');
  if (!isHttp && !isHttps) {
    return '接口地址必须以 https:// 或回环 http:// 开头';
  }
  if (draftValue.includes('?') || draftValue.includes('#')) {
    return '接口地址不能包含查询参数（?）或片段（#）';
  }
  const afterScheme = isHttp ? draftValue.slice(7) : draftValue.slice(8);
  const slashIdx = afterScheme.indexOf('/');
  const authority = slashIdx === -1 ? afterScheme : afterScheme.slice(0, slashIdx);
  const rawPath = slashIdx === -1 ? null : afterScheme.slice(slashIdx);
  if (!authority || authority.includes('@') || authority.endsWith(':')) {
    return '接口地址主机或端口格式无效，且不能包含用户信息';
  }
  if (rawPath !== null) {
    if (rawPath.includes('//')) {
      return '接口地址路径中不能包含连续斜杠 //';
    }
    const lowerPath = rawPath.toLowerCase();
    if (lowerPath.includes('%2f') || lowerPath.includes('%5c')) {
      return '接口地址路径中不能包含编码斜杠';
    }
    const inner = rawPath.replace(/^\/+/, '').replace(/\/+$/, '');
    if (inner.length > 0) {
      const segments = inner.split('/');
      for (const seg of segments) {
        const lowerSeg = seg.toLowerCase();
        if (
          seg === '' ||
          seg === '.' ||
          seg === '..' ||
          lowerSeg === '%2e' ||
          lowerSeg === '%2e%2e' ||
          lowerSeg === '.%2e' ||
          lowerSeg === '%2e.'
        ) {
          return '接口地址路径中不能包含 . 或 .. 段';
        }
      }
    }
  }
  let parsed: URL;
  try {
    parsed = new URL(draftValue);
  } catch {
    return '请输入合法的 URL 地址';
  }
  if (parsed.username !== '' || parsed.password !== '') {
    return '接口地址不能包含用户信息';
  }
  if (isHttp) {
    let hostPart = '';
    let portPart = '';
    if (authority.startsWith('[')) {
      const closeIdx = authority.indexOf(']');
      if (closeIdx === -1 || authority[closeIdx + 1] !== ':') {
        return 'http:// 仅支持回环 IP 地址与非零端口（如 http://[::1]:8317）';
      }
      hostPart = authority.slice(0, closeIdx + 1);
      portPart = authority.slice(closeIdx + 2);
      if (parsed.hostname !== '[::1]') {
        return 'http:// 仅支持回环 IP 地址（127.0.0.1 或 [::1]），其他主机请使用 https://';
      }
    } else {
      const colonIdx = authority.lastIndexOf(':');
      if (colonIdx === -1) {
        return 'http:// 回环地址必须显式指定非零端口（如 http://127.0.0.1:8317）';
      }
      hostPart = authority.slice(0, colonIdx);
      portPart = authority.slice(colonIdx + 1);
      if (!isLoopbackIpv4Host(hostPart)) {
        return 'http:// 仅支持回环 IP 地址（127.0.0.1 或 [::1]），其他主机请使用 https://';
      }
    }
    if (!/^[1-9][0-9]*$/.test(portPart) || Number(portPart) > 65535) {
      return '接口地址端口必须是 1 到 65535 之间的整数';
    }
    return null;
  }
  if (parsed.port === '0' || authority.endsWith(':0')) {
    return '接口地址端口不能为 0';
  }
  if (
    !parsed.hostname ||
    parsed.hostname === '0.0.0.0' ||
    parsed.hostname === '[::]'
  ) {
    return '接口地址主机名无效';
  }
  return null;
}

function validateLoopbackOrigin(item: SettingItemView, draftValue: unknown): string | null {
  if (draftValue === null || draftValue === undefined || draftValue === '') {
    return null;
  }
  if (typeof draftValue !== 'string') {
    return '本地服务地址必须是 URL 字符串';
  }
  if (draftValue.trim() !== draftValue) {
    return '本地服务地址首尾不能包含空白字符';
  }
  if (hasControlChar(draftValue, false) || /\s/.test(draftValue) || draftValue.includes('\\')) {
    return '本地服务地址不能包含空白、控制字符或反斜杠';
  }
  if (typeof item.kind.maxChars === 'number' && unicodeScalarLength(draftValue) > item.kind.maxChars) {
    return `本地服务地址长度不能超过 ${item.kind.maxChars} 个字符`;
  }
  if (!draftValue.startsWith('http://')) {
    return '本地服务地址必须以 http:// 开头（仅支持本机回环 IP 与端口）';
  }
  const authority = draftValue.slice(7);
  if (!authority || /[/?#@]/.test(authority)) {
    return '本地服务地址不能包含路径、查询参数、片段或用户信息';
  }
  let parsed: URL;
  try {
    parsed = new URL(draftValue);
  } catch {
    return '请输入合法的回环 HTTP 来源（如 http://127.0.0.1:9000）';
  }
  let portPart = '';
  if (authority.startsWith('[')) {
    const closeIdx = authority.indexOf(']');
    if (closeIdx === -1 || authority[closeIdx + 1] !== ':') {
      return 'http:// 仅支持回环 IP 地址与非零端口（如 http://[::1]:9000）';
    }
    portPart = authority.slice(closeIdx + 2);
    if (parsed.hostname !== '[::1]') {
      return '本地服务地址仅支持本机回环 IP（127.x.x.x 或 [::1]）';
    }
  } else {
    const colonIdx = authority.lastIndexOf(':');
    if (colonIdx === -1) {
      return '本地服务地址必须显式指定非零端口（如 http://127.0.0.1:9000）';
    }
    const hostPart = authority.slice(0, colonIdx);
    portPart = authority.slice(colonIdx + 1);
    if (!isLoopbackIpv4Host(hostPart)) {
      return '本地服务地址仅支持本机回环 IP（127.x.x.x 或 [::1]）';
    }
  }
  if (!/^[1-9][0-9]*$/.test(portPart) || Number(portPart) > 65535) {
    return '本地服务地址端口必须是 1 到 65535 之间的整数';
  }
  return null;
}

function validateIdList(item: SettingItemView, draftValue: unknown): string | null {
  let tokens: string[];
  if (typeof draftValue === 'string') {
    tokens = draftValue
      .split(/[\s,]+/)
      .map((s) => s.trim())
      .filter(Boolean);
  } else if (Array.isArray(draftValue)) {
    tokens = [];
    for (const el of draftValue) {
      if (typeof el === 'number') {
        if (!Number.isSafeInteger(el) || el < 1) {
          return '列表中的每项都必须是正整数 QQ 号或群号';
        }
        tokens.push(String(el));
      } else if (typeof el === 'string') {
        const trimmed = el.trim();
        if (!trimmed) return '列表中的每项都必须是正整数 QQ 号或群号';
        tokens.push(trimmed);
      } else {
        return '列表中的每项都必须是正整数 QQ 号或群号';
      }
    }
  } else {
    return '请输入以逗号或空白分隔的正整数 ID 列表';
  }
  const maxItems =
    typeof item.kind.maxItems === 'number' ? item.kind.maxItems : DEFAULT_ID_LIST_MAX;
  if (tokens.length > maxItems) {
    return `ID 数量不能超过 ${maxItems} 个`;
  }
  for (const token of tokens) {
    if (!isPositiveCanonicalInt(token, SAFE_INTEGER_MAX)) {
      return `无效的 QQ 号/群号“${token}”：必须为不含前导零的正整数`;
    }
  }
  return null;
}

function validateConversationList(draftValue: unknown): string | null {
  let tokens: string[];
  if (typeof draftValue === 'string') {
    tokens = draftValue
      .split(/[\s,]+/)
      .map((s) => s.trim())
      .filter(Boolean);
  } else if (Array.isArray(draftValue)) {
    tokens = [];
    for (const el of draftValue) {
      if (typeof el !== 'string' || !el.trim()) {
        return '每项都必须为 group:<正整数> 或 private:<正整数>';
      }
      tokens.push(el.trim());
    }
  } else {
    return '请输入以逗号或空白分隔的 group:<正整数> 或 private:<正整数> 列表';
  }
  const seen = new Set<string>();
  for (const token of tokens) {
    const colon = token.indexOf(':');
    if (colon === -1) {
      return `无效的会话键“${token}”：格式须为 group:<正整数> 或 private:<正整数>`;
    }
    const kind = token.slice(0, colon);
    const id = token.slice(colon + 1);
    if ((kind !== 'group' && kind !== 'private') || !isPositiveCanonicalInt(id, I64_MAX)) {
      return `无效的会话键“${token}”：格式须为 group:<正整数> 或 private:<正整数>`;
    }
    if (seen.has(token)) {
      return `会话键“${token}”不能重复`;
    }
    seen.add(token);
  }
  return null;
}

function validatePassword(draftValue: unknown): string | null {
  if (draftValue === null || draftValue === undefined || draftValue === '') {
    return null;
  }
  if (typeof draftValue !== 'string') {
    return '密钥必须是字符串';
  }
  if (draftValue === '(hidden)' || draftValue === '(已隐藏)') {
    return '不能提交脱敏占位符，请输入真实密钥';
  }
  const bytes = utf8ByteLength(draftValue);
  if (bytes < PASSWORD_MIN_BYTES || bytes > PASSWORD_MAX_BYTES) {
    return `密钥长度需在 ${PASSWORD_MIN_BYTES} 到 ${PASSWORD_MAX_BYTES} 字节之间`;
  }
  for (let i = 0; i < draftValue.length; i += 1) {
    const code = draftValue.charCodeAt(i);
    if (code < 0x21 || code > 0x7e) {
      return '密钥只能包含可打印 ASCII 字符且不能包含空格或空白符';
    }
  }
  return null;
}

function validatePasswordList(item: SettingItemView, draftValue: unknown): string | null {
  if (draftValue === null || draftValue === undefined) {
    return null;
  }
  if (!Array.isArray(draftValue)) {
    return '密钥池必须是密钥数组';
  }
  if (draftValue.length === 0) {
    return null;
  }
  const maxItems = typeof item.kind.maxItems === 'number' ? item.kind.maxItems : 32;
  if (draftValue.length > maxItems) {
    return `密钥池最多包含 ${maxItems} 个密钥`;
  }
  const seen = new Set<string>();
  for (let i = 0; i < draftValue.length; i += 1) {
    const entry = draftValue[i];
    if (typeof entry !== 'string' || entry === '') {
      return `第 ${i + 1} 个密钥不能为空，且须为 ${PASSWORD_MIN_BYTES}–${PASSWORD_MAX_BYTES} 字节可打印 ASCII`;
    }
    const err = validatePassword(entry);
    if (err) {
      return `第 ${i + 1} 个密钥无效：${err}`;
    }
    if (seen.has(entry)) {
      return `第 ${i + 1} 个密钥与前面重复`;
    }
    seen.add(entry);
  }
  return null;
}

function validateOrderedList(item: SettingItemView, draftValue: unknown): string | null {
  if (!Array.isArray(draftValue)) {
    return '有序列表必须是数组';
  }
  const minItems = typeof item.kind.minItems === 'number' ? item.kind.minItems : 1;
  const options = Array.isArray(item.kind.options) ? item.kind.options : [];
  const maxItems =
    typeof item.kind.maxItems === 'number'
      ? item.kind.maxItems
      : options.length > 0
        ? options.length
        : 32;
  if (draftValue.length < minItems || draftValue.length > maxItems) {
    return `至少保留 ${minItems} 项，最多 ${maxItems} 项`;
  }
  const seen = new Set<string>();
  for (let i = 0; i < draftValue.length; i += 1) {
    const entry = draftValue[i];
    if (typeof entry !== 'string' || (options.length > 0 && !options.includes(entry))) {
      return `包含无效选项“${String(entry)}”`;
    }
    if (seen.has(entry)) {
      return `选项“${entry}”不能重复`;
    }
    seen.add(entry);
  }
  return null;
}

function validateTimeZone(draftValue: unknown): string | null {
  if (typeof draftValue !== 'string') {
    return '请输入 host 或合法的 IANA 时区名';
  }
  if (draftValue === 'host') {
    return null;
  }
  if (
    draftValue.length === 0 ||
    utf8ByteLength(draftValue) > 128 ||
    !/^[A-Za-z0-9/_+-]+$/.test(draftValue)
  ) {
    return '请输入 host 或合法的 IANA 时区名（如 Asia/Shanghai）';
  }
  try {
    new Intl.DateTimeFormat(undefined, { timeZone: draftValue });
  } catch {
    return `无法识别的 IANA 时区名“${draftValue}”`;
  }
  return null;
}

function validateRouteTokens(item: SettingItemView, draftValue: unknown): string | null {
  let resolved: unknown = draftValue;
  if (typeof draftValue === 'string') {
    const trimmed = draftValue.trim();
    if (!trimmed) {
      return '请输入合法的 JSON 对象（如 {}）';
    }
    try {
      resolved = JSON.parse(trimmed);
    } catch {
      return '必须是合法的 JSON 对象 {...}';
    }
  }
  if (!resolved || typeof resolved !== 'object' || Array.isArray(resolved)) {
    return '必须是路由 ID 到整数的 JSON 对象 {...}';
  }
  for (const [k, v] of Object.entries(resolved as Record<string, unknown>)) {
    if (!isValidModelId(k, MODEL_ID_MAX_CHARS) || k.trim() !== k) {
      return `路由键“${k}”无效（1–${MODEL_ID_MAX_CHARS} 个非控制字符且首尾无空白）`;
    }
    const err = validateNumericBounds(v, {
      integer: true,
      min: item.kind.min,
      max: item.kind.max,
      kindLabel: '上下文窗口大小',
    });
    if (err || typeof v !== 'number') {
      return `路由“${k}”的窗口值无效：${err ?? '必须是整数'}`;
    }
  }
  return null;
}

const DEFAULT_TTS_EMOTIONS = ['neutral', 'happy', 'sad', 'angry', 'gentle', 'playful'];
const DEFAULT_TTS_PROMPT_LANGS = ['zh', 'en', 'ja', 'yue', 'ko'];

function isConfinedRefPathSyntax(rawRef: string): boolean {
  const raw = rawRef.trim();
  if (!raw || hasControlChar(raw, false)) return false;
  const lower = raw.toLowerCase();
  if (
    lower.includes('://') ||
    /^[a-z][a-z0-9+.-]*:/.test(lower) ||
    raw.startsWith('~') ||
    raw.startsWith('/') ||
    raw.startsWith('\\') ||
    raw.includes('\0')
  ) {
    return false;
  }
  const parts = raw.replace(/\\/g, '/').split('/');
  return !parts.some((p) => p === '..');
}

function validateEmotionRefs(item: SettingItemView, draftValue: unknown): string | null {
  let resolved: unknown = draftValue;
  if (typeof draftValue === 'string') {
    const trimmed = draftValue.trim();
    if (!trimmed) {
      return '请输入合法的 JSON 对象（如 {}）';
    }
    try {
      resolved = JSON.parse(trimmed);
    } catch {
      return '必须是合法的 JSON 对象 {...}';
    }
  }
  if (!resolved || typeof resolved !== 'object' || Array.isArray(resolved)) {
    return '必须是情绪名到参考配置对象的 JSON 对象 {...}';
  }
  const allowedEmotions = Array.isArray(item.kind.emotions)
    ? item.kind.emotions
    : DEFAULT_TTS_EMOTIONS;
  const allowedLangs = Array.isArray(item.kind.promptLangs)
    ? item.kind.promptLangs
    : DEFAULT_TTS_PROMPT_LANGS;
  const maxPathChars = typeof item.kind.maxPathChars === 'number' ? item.kind.maxPathChars : 512;
  const maxPromptChars =
    typeof item.kind.maxPromptChars === 'number' ? item.kind.maxPromptChars : 1000;

  for (const [emotion, entry] of Object.entries(resolved as Record<string, unknown>)) {
    if (!allowedEmotions.includes(emotion)) {
      return `不支持的情绪键“${emotion}”（仅支持 ${allowedEmotions.join(' / ')}）`;
    }
    if (!entry || typeof entry !== 'object' || Array.isArray(entry)) {
      return `情绪“${emotion}”的值必须是 JSON 对象`;
    }
    const obj = entry as Record<string, unknown>;
    for (const key of Object.keys(obj)) {
      if (key !== 'refAudioPath' && key !== 'promptText' && key !== 'promptLang') {
        return `情绪“${emotion}”包含不支持的字段“${key}”`;
      }
    }
    if (typeof obj.refAudioPath !== 'string' || !obj.refAudioPath.trim()) {
      return `情绪“${emotion}”缺少非空 refAudioPath`;
    }
    if (unicodeScalarLength(obj.refAudioPath.trim()) > maxPathChars) {
      return `情绪“${emotion}”的 refAudioPath 不能超过 ${maxPathChars} 个字符`;
    }
    if (!isConfinedRefPathSyntax(obj.refAudioPath)) {
      return `情绪“${emotion}”的 refAudioPath 必须是语音库或 resources 内的相对路径`;
    }
    if (typeof obj.promptText !== 'string' || !obj.promptText.trim()) {
      return `情绪“${emotion}”缺少非空 promptText`;
    }
    if (
      hasControlChar(obj.promptText, true) ||
      unicodeScalarLength(obj.promptText) > maxPromptChars
    ) {
      return `情绪“${emotion}”的 promptText 须不超过 ${maxPromptChars} 字符且不含非法控制字符`;
    }
    if (
      obj.promptLang !== undefined &&
      obj.promptLang !== null &&
      (typeof obj.promptLang !== 'string' || !allowedLangs.includes(obj.promptLang))
    ) {
      return `情绪“${emotion}”的 promptLang 必须是 ${allowedLangs.join(' / ')} 之一`;
    }
  }
  return null;
}

function validateStringDraft(
  draftValue: unknown,
  opts: { allowNewlineAndTab: boolean; maxChars?: number },
): string | null {
  if (typeof draftValue !== 'string') {
    return '文本内容必须是字符串';
  }
  if (hasControlChar(draftValue, opts.allowNewlineAndTab)) {
    return opts.allowNewlineAndTab
      ? '文本除换行和制表符外不能包含控制字符（含 \\r）'
      : '单行文本不能包含换行、制表符或其他控制字符';
  }
  if (typeof opts.maxChars === 'number' && unicodeScalarLength(draftValue) > opts.maxChars) {
    return `文本长度不能超过 ${opts.maxChars} 个字符`;
  }
  return null;
}

export function validateSettingDraft(item: SettingItemView, draftValue: unknown): string | null {
  if (draftValue === undefined) {
    return null;
  }
  const kind = item.kind;
  switch (kind.type) {
    case 'switch':
      return typeof draftValue === 'boolean' ? null : '开关值必须为开启或关闭';
    case 'integer':
      return validateNumericBounds(draftValue, {
        integer: true,
        min: kind.min,
        max: kind.max,
        kindLabel: '整数值',
      });
    case 'number':
      return validateNumericBounds(draftValue, {
        integer: false,
        min: kind.min,
        max: kind.max,
        kindLabel: '数值',
      });
    case 'probability':
      return validateNumericBounds(draftValue, {
        integer: false,
        min: typeof kind.min === 'number' ? kind.min : 0,
        max: typeof kind.max === 'number' ? kind.max : 1,
        kindLabel: '概率值',
      });
    case 'route list':
      return validateRouteList(item, draftValue);
    case 'model endpoint':
      return validateModelEndpoint(item, draftValue);
    case 'loopback origin':
      return validateLoopbackOrigin(item, draftValue);
    case 'id list':
      return validateIdList(item, draftValue);
    case 'conversation list':
      return validateConversationList(draftValue);
    case 'daily time':
      if (typeof draftValue !== 'string' || !/^(?:[01][0-9]|2[0-3]):[0-5][0-9]$/.test(draftValue)) {
        return '时间格式须为 HH:MM（00:00–23:59）';
      }
      return null;
    case 'text':
      return validateStringDraft(draftValue, {
        allowNewlineAndTab: true,
        maxChars: kind.maxChars,
      });
    case 'string':
      return validateStringDraft(draftValue, {
        allowNewlineAndTab: kind.singleLine !== true,
        maxChars: kind.maxChars,
      });
    case 'model id': {
      if (typeof draftValue !== 'string') {
        return '模型 ID 必须是字符串';
      }
      const maxChars = typeof kind.maxChars === 'number' ? kind.maxChars : MODEL_ID_MAX_CHARS;
      if (!isValidModelId(draftValue, maxChars)) {
        return `模型 ID 须为 1–${maxChars} 个字符，且不含控制字符`;
      }
      return null;
    }
    case 'route id': {
      const maxChars = typeof kind.maxChars === 'number' ? kind.maxChars : ROUTE_ID_MAX_CHARS;
      if (typeof draftValue !== 'string' || !isValidRouteId(draftValue, maxChars)) {
        return `路由 ID 须为 1–${maxChars} 个英文字母、数字、点、下划线或连字符，且不能为 default`;
      }
      return null;
    }
    case 'owner id':
      if (typeof draftValue === 'number') {
        if (!Number.isSafeInteger(draftValue) || draftValue < 1) {
          return '所有者 QQ 号必须是正整数';
        }
        return null;
      }
      if (
        typeof draftValue === 'string' &&
        isPositiveCanonicalInt(draftValue.trim(), SAFE_INTEGER_MAX)
      ) {
        return null;
      }
      return '所有者 QQ 号必须是正整数（不可含前导零）';
    case 'time zone':
      return validateTimeZone(draftValue);
    case 'choice':
      if (
        Array.isArray(kind.options) &&
        (typeof draftValue !== 'string' || !kind.options.includes(draftValue))
      ) {
        return `请选择有效的选项（${kind.options.join(' / ')}）`;
      }
      return null;
    case 'password':
      return validatePassword(draftValue);
    case 'password list':
      return validatePasswordList(item, draftValue);
    case 'ordered list':
      return validateOrderedList(item, draftValue);
    case 'route tokens':
      return validateRouteTokens(item, draftValue);
    case 'emotion refs':
      return validateEmotionRefs(item, draftValue);
    default:
      return null;
  }
}

export function validateAddConversationId(raw: string): string | null {
  const trimmed = raw.trim();
  if (!trimmed) {
    return '请输入 QQ 群号或用户 QQ 号';
  }
  if (!/^[1-9][0-9]*$/.test(trimmed)) {
    return '请输入有效的正整数 QQ 号或群号（不可含前导零或非数字字符）';
  }
  try {
    if (BigInt(trimmed) > I64_MAX) {
      return 'QQ 号或群号超出有效整数范围';
    }
  } catch {
    return '请输入有效的正整数 QQ 号或群号';
  }
  return null;
}

function truncatePreview(text: string, maxLen = 48): string {
  const chars = Array.from(text);
  if (chars.length <= maxLen) return text;
  return `${chars.slice(0, maxLen - 1).join('')}…`;
}

export function formatSettingDefaultPreview(item: SettingItemView): string | null {
  if (item.kind.type === 'password' || item.kind.type === 'password list' || item.redacted === true) {
    return null;
  }
  if (item.default === undefined) {
    return null;
  }
  if (item.default === null) {
    return '（未配置 / 跟随系统默认）';
  }
  if (typeof item.default === 'boolean') {
    return item.default ? '开启' : '关闭';
  }
  if (typeof item.default === 'number') {
    return String(item.default);
  }
  if (typeof item.default === 'string') {
    if (item.default === '') {
      return '（空文本）';
    }
    return truncatePreview(item.default);
  }
  if (Array.isArray(item.default)) {
    if (item.default.length === 0) {
      return '（空列表 []）';
    }
    if (item.default.every((v) => typeof v === 'string' || typeof v === 'number')) {
      return truncatePreview(item.default.join(', '));
    }
    return truncatePreview(JSON.stringify(item.default));
  }
  if (typeof item.default === 'object') {
    const keys = Object.keys(item.default as Record<string, unknown>);
    if (keys.length === 0) {
      return '（空对象 {}）';
    }
    return truncatePreview(JSON.stringify(item.default));
  }
  return String(item.default);
}
