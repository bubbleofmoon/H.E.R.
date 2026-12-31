import React, { useState } from 'react';
import { KeyRound, ShieldCheck } from 'lucide-react';
import { ApiRequestError, submitFirstRunSetup } from '../api/client';
import { Button, Callout } from '../components/Primitives';
import { AuthField, AuthLayout } from '../layouts/AuthLayout';
import { useConsole } from '../stores/consoleStore';

export const SetupPage: React.FC = () => {
  const { authStatus, navigate, pushToast, authenticate } = useConsole();
  const [token, setToken] = useState('');
  const [pwd, setPwd] = useState('');
  const [pwd2, setPwd2] = useState('');
  const [errorMessage, setErrorMessage] = useState<string | null>(null);
  const [invalid, setInvalid] = useState<'token' | 'password' | 'confirmation'>();
  const [submitting, setSubmitting] = useState(false);

  const tokenFile = authStatus?.tokenFile || 'data/console-token';
  const fromConfig = tokenFile === 'config/config.json';

  const handleSubmit = async (e: React.FormEvent<HTMLFormElement>) => {
    e.preventDefault();
    const field = !token.trim() ? 'token'
      : [...pwd].length < 8 ? 'password'
      : pwd !== pwd2 ? 'confirmation' : undefined;
    setInvalid(field);
    setErrorMessage(null);
    if (field) {
      const ids = { token: 'setup-console-token', password: 'setup-password', confirmation: 'setup-password-confirm' };
      const input = e.currentTarget.elements.namedItem(ids[field]);
      if (input instanceof HTMLInputElement) input.focus();
      return;
    }
    setSubmitting(true);
    try {
      await authenticate(() => submitFirstRunSetup(token.trim(), pwd), '/');
    } catch (err) {
      if (err instanceof ApiRequestError) {
        if (err.status === 409) {
          pushToast('管理员密码已设置，请使用密码登录', 'info');
          navigate('login');
          return;
        }
        setErrorMessage(err.message);
      } else {
        setErrorMessage('初始化请求失败，请检查本地控制台连接');
      }
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <AuthLayout
      icon={KeyRound}
      title="首次设置管理员密码"
      subtitle="仅在未设置密码的首次启动时出现"
    >
      <Callout id="setup-token-help" tone="neutral" className="mt-5 wrap-anywhere">
        {fromConfig ? (
          <>
            在本机 HER 运行目录中打开 <code className="font-mono font-semibold">config/config.json</code>，
            复制 <code className="font-mono font-semibold">consoleToken</code> 的值。
          </>
        ) : (
          <>
            请从本机 HER 运行目录下的 <code className="font-mono font-semibold">{tokenFile}</code> 复制控制台令牌。
            若 <code className="font-mono">config/config.json</code> 中已设置{' '}
            <code className="font-mono">consoleToken</code>，以该字段的值为准。
          </>
        )}
      </Callout>

      <form onSubmit={(e) => void handleSubmit(e)} className="mt-5 space-y-4 text-body">
        {errorMessage && (
          <Callout tone="danger" role="alert" compact>{errorMessage}</Callout>
        )}
        <AuthField
          id="setup-console-token"
          label="控制台令牌"
          helpId="setup-token-help"
          value={token}
          autoComplete="off"
          placeholder="请粘贴控制台令牌"
          error={invalid === 'token' ? '请填写初始化控制台令牌' : undefined}
          onChange={(e) => {
            setToken(e.target.value);
            if (invalid === 'token') setInvalid(undefined);
          }}
        />
        <AuthField
          id="setup-password"
          label="新管理员密码（至少 8 位）"
          value={pwd}
          autoComplete="new-password"
          error={invalid === 'password' ? '管理员密码至少需要 8 个字符' : undefined}
          onChange={(e) => {
            setPwd(e.target.value);
            if (invalid !== 'token') setInvalid(undefined);
          }}
        />
        <AuthField
          id="setup-password-confirm"
          label="确认新密码"
          value={pwd2}
          autoComplete="new-password"
          error={invalid === 'confirmation' ? '两次输入的密码不一致' : undefined}
          onChange={(e) => {
            setPwd2(e.target.value);
            if (invalid === 'confirmation') setInvalid(undefined);
          }}
        />
        <Button type="submit" variant="primary" disabled={submitting} className="w-full">
          <ShieldCheck className="h-4 w-4" aria-hidden={true} />
          <span>{submitting ? '正在提交…' : '完成设置并进入控制台'}</span>
        </Button>
      </form>
    </AuthLayout>
  );
};
