import React from 'react';
import { AlertTriangle, Home, RotateCcw, X } from 'lucide-react';
import { Button, Card } from './Primitives';

export interface ErrorBoundaryProps {
  scope: 'page' | 'drawer';
  resetKey: string;
  onGoOverview?: () => void;
  onCloseDrawer?: () => void;
  children: React.ReactNode;
}

interface ErrorBoundaryState {
  error: Error | null;
  prevResetKey: string;
}

function sanitizeErrorText(raw: string): string {
  return raw
    .split(/\r?\n/)
    .filter((line) => !/^\s*at\s+\S+/.test(line))
    .map((line) =>
      line
        .replace(/\b(cookie|set-cookie)\s*:\s*[^\r\n]+/gi, '$1: [REDACTED]')
        .replace(/\b(Bearer)\s+[^\s,;'"`&]+/gi, '$1 [REDACTED]')
        .replace(
          /(["']?\b(?:x-console-token|console_?token|access_?token|refresh_?token|auth_?token|token|password|passwd|pwd|secret|api[-_]?key|session(?:[-_]?id)?|her_session|cookie|set-cookie)\b["']?\s*[:=]\s*)(?:"[^"]*"|'[^']*'|[^\s&;,\]})]+)/gi,
          '$1[REDACTED]',
        )
        .replace(
          /\b(authorization\s*[:=]\s*)(?!Bearer\b)(?:"[^"]*"|'[^']*'|[^\s,;]+)/gi,
          '$1[REDACTED]',
        ),
    )
    .join(' ')
    .trim();
}

export class ErrorBoundary extends React.Component<ErrorBoundaryProps, ErrorBoundaryState> {
  constructor(props: ErrorBoundaryProps) {
    super(props);
    this.state = {
      error: null,
      prevResetKey: props.resetKey,
    };
  }

  static getDerivedStateFromError(error: Error): Partial<ErrorBoundaryState> {
    return { error };
  }

  static getDerivedStateFromProps(
    props: ErrorBoundaryProps,
    state: ErrorBoundaryState,
  ): Partial<ErrorBoundaryState> | null {
    if (props.resetKey !== state.prevResetKey) {
      return {
        error: null,
        prevResetKey: props.resetKey,
      };
    }
    return null;
  }

  override componentDidCatch(_error: Error, _info: React.ErrorInfo): void {
    // Error state is already captured via getDerivedStateFromError.
    void _error;
    void _info;
  }

  private handleRetry = (): void => {
    this.setState({ error: null });
  };

  private handleGoOverview = (): void => {
    this.setState({ error: null });
    this.props.onGoOverview?.();
  };

  private handleCloseDrawer = (): void => {
    this.setState({ error: null });
    this.props.onCloseDrawer?.();
  };

  override render(): React.ReactNode {
    const { error } = this.state;
    if (!error) {
      return this.props.children;
    }

    const isDrawer = this.props.scope === 'drawer';
    const sanitizedName = sanitizeErrorText(error.name || 'Error') || 'Error';
    const sanitizedMessage = sanitizeErrorText(error.message || '未知渲染错误') || '未知渲染错误';

    const card = (
      <Card danger className="p-4">
        <div role="alert" className="space-y-3 text-xs">
          <div className="flex items-start gap-2.5">
            <div className="flex h-8 w-8 shrink-0 items-center justify-center rounded-full bg-[var(--danger-soft)] text-[var(--danger)]">
              <AlertTriangle className="h-4 w-4" />
            </div>
            <div className="min-w-0 flex-1">
              <h2 className="text-[14px] font-semibold text-[var(--text-primary)]">
                {isDrawer ? '抽屉视图渲染异常' : '页面渲染发生异常'}
              </h2>
              <p className="mt-1 leading-relaxed text-[var(--text-secondary)]">
                {isDrawer
                  ? '当前检视内容遇到意外错误，主页面与其他导航不受影响。'
                  : '当前视图遇到意外错误，已隔离以防止控制台白屏，侧边栏与顶部导航仍可正常使用。'}
              </p>
            </div>
          </div>

          <div className="flex flex-wrap items-center gap-2">
            <Button size="sm" variant="primary" onClick={this.handleRetry}>
              <RotateCcw className="h-3.5 w-3.5" />
              重试
            </Button>
            {this.props.onGoOverview && (
              <Button size="sm" variant="secondary" onClick={this.handleGoOverview}>
                <Home className="h-3.5 w-3.5" />
                返回总览
              </Button>
            )}
            {isDrawer && this.props.onCloseDrawer && (
              <Button size="sm" variant="ghost" onClick={this.handleCloseDrawer}>
                <X className="h-3.5 w-3.5" />
                关闭抽屉
              </Button>
            )}
          </div>

          <details className="rounded border border-[var(--border-hairline)] bg-[var(--bg-surface)] px-3 py-2 text-[11px] text-[var(--text-secondary)]">
            <summary className="cursor-pointer font-medium text-[var(--text-primary)]">
              错误详情（已脱敏）
            </summary>
            <p className="mt-1.5 break-all font-mono text-[var(--text-muted)]">
              {sanitizedName}: {sanitizedMessage}
            </p>
          </details>
        </div>
      </Card>
    );

    if (isDrawer) {
      return <div className="p-4">{card}</div>;
    }
    return card;
  }
}
