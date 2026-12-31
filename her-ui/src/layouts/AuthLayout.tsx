import React from 'react';
import type { LucideIcon } from 'lucide-react';
import { Card, TextInput } from '../components/Primitives';

export function AuthLayout({ icon: Icon, title, subtitle, children }: {
  icon: LucideIcon;
  title: string;
  subtitle: React.ReactNode;
  children: React.ReactNode;
}) {
  return (
    <main className="flex min-h-full flex-col items-center bg-canvas px-4 py-6 sm:py-10">
      <Card className="my-auto w-full max-w-md p-5 shadow-floating sm:p-6">
        <div className="flex items-center gap-3">
          <div className="flex h-10 w-10 shrink-0 items-center justify-center rounded-lg bg-accent-soft text-accent-fg">
            <Icon className="h-5 w-5" aria-hidden="true" />
          </div>
          <div className="min-w-0">
            <h1 className="text-heading font-semibold text-fg">{title}</h1>
            <p className="mt-0.5 text-compact text-fg-muted wrap-anywhere">{subtitle}</p>
          </div>
        </div>
        {children}
      </Card>
    </main>
  );
}

export function AuthField({ id, label, error, helpId, ...input }: {
  id: string;
  label: string;
  value: string;
  onChange: React.ChangeEventHandler<HTMLInputElement>;
  autoComplete: 'current-password' | 'new-password' | 'off';
  placeholder?: string;
  error?: string;
  helpId?: string;
}) {
  const errorId = `${id}-error`;
  const description = [error && errorId, helpId].filter(Boolean).join(' ');
  return (
    <div>
      <label htmlFor={id} className="mb-1.5 block font-medium text-fg-secondary">{label}</label>
      <TextInput
        {...input}
        id={id}
        type="password"
        aria-required="true"
        invalid={Boolean(error)}
        aria-describedby={description || undefined}
      />
      {error && <p id={errorId} role="alert" className="mt-1 text-compact text-danger-fg">{error}</p>}
    </div>
  );
}
