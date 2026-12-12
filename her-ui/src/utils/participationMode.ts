export const MODE_OPTIONS = [
  { value: 'mimic', name: '二代仿真' },
  { value: 'chatonly', name: '普通聊天' },
  { value: 'closed-agent', name: '管理员代理' },
].map(({ value, name }) => ({ value, name, label: `${name} (${value})` }));

export function canonicalMode(raw: string): string {
  const mode = raw.trim();
  if (mode === 'chat') return 'chatonly';
  if (mode === 'reserved2' || mode === 'simulation') return 'mimic';
  return mode;
}
