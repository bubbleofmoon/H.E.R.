import React, { useEffect, useState } from 'react';
import { Lock } from 'lucide-react';
import { ApiRequestError, submitPasswordLogin } from '../api/client';
import { sanitizeNextPath } from '../catalog/navigation';
import { Button, Callout } from '../components/Primitives';
import { AuthField, AuthLayout } from '../layouts/AuthLayout';
import { useConsole } from '../stores/consoleStore';

export const LoginPage: React.FC = () => {
  const {
    authStatus,
    expiredNotice,
    clearExpiredNotice,
    navigate,
    nextPathAfterAuth,
    authenticate,
  } = useConsole();

  const [password, setPassword] = useState('');
  const [missingPassword, setMissingPassword] = useState(false);
  const [errorMessage, setErrorMessage] = useState<string | null>(null);
  const serverRetry = authStatus?.retryAfterSeconds ?? 0;
  const [cooldownOverride, setCooldownOverride] = useState<{
    source: number;
    value: number;
  } | null>(null);
  const cooldownSeconds =
    cooldownOverride && cooldownOverride.source === serverRetry
      ? cooldownOverride.value
      : serverRetry;
  const [submitting, setSubmitting] = useState(false);

  useEffect(() => {
    if (cooldownSeconds <= 0) return;
    const timer = window.setInterval(() => {
      setCooldownOverride((prev) => {
        const current = prev && prev.source === serverRetry ? prev.value : serverRetry;
        return { source: serverRetry, value: current > 1 ? current - 1 : 0 };
      });
    }, 1000);
    return () => window.clearInterval(timer);
  }, [cooldownSeconds, serverRetry]);

  const handleSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!password) {
      setErrorMessage(null);
      setMissingPassword(true);
      e.currentTarget.querySelector<HTMLInputElement>('#login-password')?.focus();
      return;
    }
    setSubmitting(true);
    setErrorMessage(null);
    clearExpiredNotice();
    try {
      const queryNext = sanitizeNextPath(new URLSearchParams(window.location.search).get('next'));
      const destination = queryNext ?? sanitizeNextPath(nextPathAfterAuth) ?? '/';
      await authenticate(() => submitPasswordLogin(password), destination);
    } catch (err) {
      if (err instanceof ApiRequestError) {
        if (err.payload.passwordSet === false) {
          navigate('setup');
          return;
        }
        const retry = Number(err.payload.retryAfterSeconds ?? 0);
        if (Number.isFinite(retry) && retry > 0) {
          setCooldownOverride({ source: serverRetry, value: Math.ceil(retry) });
        }
        setErrorMessage(err.message);
      } else {
        setErrorMessage('登录请求失败，请检查本地控制台连接');
      }
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <AuthLayout
      icon={Lock}
      title="HER 控制台登录"
      subtitle={<>仅限管理员 · {authStatus?.canonicalOrigin || 'http://her.localhost'}</>}
    >
      <form onSubmit={(e) => void handleSubmit(e)} className="mt-5 space-y-4 text-body">
        {expiredNotice && (
          <Callout tone="warn" compact>
            {expiredNotice}
          </Callout>
        )}

        {cooldownSeconds > 0 && (
          <Callout tone="warn" compact>
            尝试次数过多，请在 {cooldownSeconds} 秒后重试（忘记密码可使用{' '}
            <code className="font-mono">her-cli console reset-password</code> 重置）。
          </Callout>
        )}

        {errorMessage && (
          <Callout tone="danger" role="alert" compact>
            {errorMessage}
          </Callout>
        )}

        <AuthField
          id="login-password"
          label="管理员密码"
          autoComplete="current-password"
          value={password}
          error={missingPassword ? '请输入管理员密码' : undefined}
          onChange={(e) => {
            setPassword(e.target.value);
            setMissingPassword(false);
          }}
          placeholder="输入管理员密码…"
        />
        <Button
          type="submit"
          variant="primary"
          disabled={submitting || cooldownSeconds > 0}
          className="w-full"
        >
          {submitting
            ? '正在验证…'
            : cooldownSeconds > 0
              ? `请等待 ${cooldownSeconds} 秒后重试`
              : '登录控制台'}
        </Button>

        {authStatus?.passwordSet === false && (
          <button
            type="button"
            onClick={() => navigate('setup')}
            className="block min-h-7 w-full rounded-md text-center text-compact text-accent-fg hover:underline"
          >
            尚未设置管理员密码？前往首次设置
          </button>
        )}
      </form>
    </AuthLayout>
  );
};
