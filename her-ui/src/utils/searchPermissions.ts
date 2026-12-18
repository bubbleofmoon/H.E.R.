import type { SettingsSearchPolicy } from '../api/client';
import type { DetailedModelRoute } from '../api/config';

export const searchDraftKeys = [
  'webSearch.mode', 'webSearch.automation', 'webSearch.provider',
  'webSearch.providerOrder', 'webSearch.model',
] as const;

const searchModes = ['off', 'managed', 'native'] as const;
const searchLabels = { off: 'Off', managed: 'Managed', native: 'Native' };
const label = (rank: number) => rank < 0 ? '不可用' : searchLabels[searchModes[rank]];

function limitRank(value: unknown) {
  if (value === 'route') return 2;
  if (value === 'managed') return 1;
  if (value === 'off') return 0;
  return -1;
}

export function searchPermissions(
  route: DetailedModelRoute,
  policy: SettingsSearchPolicy | null | undefined,
  conversation: unknown = 'route',
) {
  const defaultNative = route.protocol === 'responses' &&
    route.id === '1214' && route.model === 'deepseek-v4.1-flash-1214';
  const choice = route.search ?? (defaultNative ? 'native' : 'managed');
  const configured = searchModes.indexOf(choice);
  const unavailable = (warning: string) => ({
    route: label(configured) + (route.search == null ? '（继承）' : ''),
    interactive: '不可用', automation: '不可用', warning,
  });
  if (choice === 'native' && route.protocol !== 'responses') {
    return unavailable('Native 需要 Responses 协议。');
  }
  if (!policy) return unavailable('检索设置暂不可用。');
  const interactive = Math.min(configured, limitRank(policy.mode), limitRank(conversation));
  const automation = limitRank(policy.automation);
  if (interactive < 0 || automation < 0) return unavailable('检索权限设置无效。');
  if (policy.provider == null) return unavailable('所选受控检索服务商不受支持。');
  if (policy.providerOrder === 'invalid') return unavailable('检索通道优先级无效。');
  if (policy.provider === 'responses') {
    if (policy.maxUsesConfigured) return unavailable('Responses 检索无法执行检索次数上限。');
    if (!policy.explicitModel) return unavailable('Responses 检索需要显式设置检索模型。');
  }
  const managedOnly = policy.provider !== 'auto' || policy.providerOrder === 'explicit' ||
    policy.endpointRestricted || policy.maxUsesConfigured;
  const ceiling = managedOnly ? Math.min(interactive, 1) : interactive;
  return {
    route: label(configured) + (route.search == null ? '（继承）' : ''),
    interactive: label(ceiling),
    automation: label(Math.min(ceiling, automation)),
    warning: managedOnly && interactive === 2 ? '本地检索设置要求 Managed。' : '',
  };
}
