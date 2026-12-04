import React from 'react';
import { AlertTriangle, CheckCircle2, Info } from 'lucide-react';

export type CalloutTone = 'neutral' | 'accent' | 'success' | 'warn' | 'danger';
export type ControlSize = 'sm' | 'md';

const CONTROL_HEIGHTS: Record<ControlSize, string> = {
  sm: 'h-7',
  md: 'h-8',
};

const CONTROL_TEXT_SIZES: Record<ControlSize, string> = {
  sm: 'text-compact',
  md: 'text-body',
};

function resolveInvalid(invalid?: boolean, ariaInvalid?: React.AriaAttributes['aria-invalid']): boolean {
  return Boolean(invalid) || ariaInvalid === true || ariaInvalid === 'true';
}

function fieldSurfaceClasses(
  isInvalid: boolean,
  mono: boolean,
  textSizeClass = 'text-compact',
): string {
  const borderAndFocus = isInvalid
    ? 'border-danger-fg focus-visible:border-danger-fg focus-visible:ring-2 focus-visible:ring-danger-fg/25'
    : 'border-strong focus-visible:border-accent-fg focus-visible:ring-2 focus-visible:ring-accent-fg/25';
  const fontClass = mono ? 'font-mono ' : '';
  return `w-full rounded-md border bg-surface ${textSizeClass} text-fg placeholder:text-fg-muted shadow-control transition-[color,background-color,border-color] disabled:cursor-not-allowed disabled:opacity-50 ${fontClass}${borderAndFocus}`;
}

const CALLOUT_TONES: Record<
  CalloutTone,
  {
    container: string;
    icon: string;
    title: string;
    DefaultIcon: React.ComponentType<{ className?: string; 'aria-hidden'?: boolean }>;
  }
> = {
  neutral: {
    container: 'bg-subtle border-hairline text-fg-secondary',
    icon: 'text-fg-muted',
    title: 'text-fg',
    DefaultIcon: Info,
  },
  accent: {
    container: 'bg-accent-soft border-accent-border text-accent-fg',
    icon: 'text-accent-fg',
    title: 'text-accent-fg',
    DefaultIcon: Info,
  },
  success: {
    container: 'bg-success-soft border-success-border text-success-fg',
    icon: 'text-success-fg',
    title: 'text-success-fg',
    DefaultIcon: CheckCircle2,
  },
  warn: {
    container: 'bg-warn-soft border-warn-border text-warn-fg',
    icon: 'text-warn-fg',
    title: 'text-warn-fg',
    DefaultIcon: AlertTriangle,
  },
  danger: {
    container: 'bg-danger-soft border-danger-border text-danger-fg',
    icon: 'text-danger-fg',
    title: 'text-danger-fg',
    DefaultIcon: AlertTriangle,
  },
};

export interface CalloutProps extends Omit<React.HTMLAttributes<HTMLDivElement>, 'title'> {
  tone?: CalloutTone;
  title?: React.ReactNode;
  icon?: React.ReactNode | false;
  actions?: React.ReactNode;
  compact?: boolean;
  role?: 'note' | 'status' | 'alert';
  ref?: React.Ref<HTMLDivElement>;
}

/** Semantic feedback callout with Primer/Fluent border pairing and configurable ARIA role. */
export const Callout: React.FC<CalloutProps> = ({
  tone = 'neutral',
  title,
  icon,
  actions,
  compact = false,
  role = 'note',
  className = '',
  children,
  ref,
  ...rest
}) => {
  const toneStyle = CALLOUT_TONES[tone];
  const DefaultIcon = toneStyle.DefaultIcon;
  const paddingClass = compact ? 'px-3 py-2' : 'px-3.5 py-2.5';

  return (
    <div
      ref={ref}
      role={role}
      className={`flex items-start justify-between gap-3 rounded-md border text-compact ${paddingClass} ${toneStyle.container} ${className}`}
      {...rest}
    >
      <div className="flex min-w-0 flex-1 items-start gap-2.5">
        {icon !== false && (
          <span className={`mt-0.5 shrink-0 ${toneStyle.icon}`}>
            {icon ?? <DefaultIcon className="h-4 w-4" aria-hidden={true} />}
          </span>
        )}
        <div className="min-w-0 flex-1 space-y-0.5">
          {title !== undefined && title !== null && (
            <div className={`font-semibold leading-5 ${toneStyle.title}`}>{title}</div>
          )}
          {children !== undefined && children !== null && (
            <div className="leading-relaxed text-fg">{children}</div>
          )}
        </div>
      </div>
      {actions && <div className="flex shrink-0 flex-wrap items-center gap-2">{actions}</div>}
    </div>
  );
};

export interface IconButtonProps extends React.ButtonHTMLAttributes<HTMLButtonElement> {
  label: string;
  size?: ControlSize;
  variant?: 'ghost' | 'secondary';
  ref?: React.Ref<HTMLButtonElement>;
}

const ICON_BUTTON_SIZES: Record<ControlSize, string> = {
  sm: 'h-7 w-7',
  md: 'h-8 w-8',
};

const ICON_BUTTON_VARIANTS: Record<'ghost' | 'secondary', string> = {
  ghost: 'bg-transparent text-fg-secondary border border-transparent hover:bg-hover hover:text-fg',
  secondary: 'bg-surface text-fg border border-strong shadow-control hover:bg-hover',
};

/** Square icon-only action button enforcing an accessible label and tooltip. */
export const IconButton: React.FC<IconButtonProps> = ({
  label,
  size = 'md',
  variant = 'ghost',
  type = 'button',
  title,
  className = '',
  children,
  ref,
  ...rest
}) => (
  <button
    ref={ref}
    type={type}
    aria-label={label}
    title={title ?? label}
    className={`inline-flex shrink-0 items-center justify-center rounded-md transition-[color,background-color,border-color] disabled:pointer-events-none disabled:opacity-45 ${ICON_BUTTON_SIZES[size]} ${ICON_BUTTON_VARIANTS[variant]} ${className}`}
    {...rest}
  >
    {children}
  </button>
);

export interface TextInputProps extends React.InputHTMLAttributes<HTMLInputElement> {
  controlSize?: ControlSize;
  invalid?: boolean;
  mono?: boolean;
  ref?: React.Ref<HTMLInputElement>;
}

/** Single-line text input aligned to the 28px/32px Fluent control ladder and visible focus ring. */
export const TextInput: React.FC<TextInputProps> = ({
  controlSize = 'md',
  invalid,
  mono = false,
  className = '',
  'aria-invalid': ariaInvalid,
  ref,
  ...rest
}) => {
  const isInvalid = resolveInvalid(invalid, ariaInvalid);
  return (
    <input
      ref={ref}
      aria-invalid={isInvalid ? 'true' : undefined}
      className={`${CONTROL_HEIGHTS[controlSize]} px-2.5 ${fieldSurfaceClasses(isInvalid, mono, CONTROL_TEXT_SIZES[controlSize])} ${className}`}
      {...rest}
    />
  );
};

export interface SelectProps extends React.SelectHTMLAttributes<HTMLSelectElement> {
  controlSize?: ControlSize;
  invalid?: boolean;
  mono?: boolean;
  ref?: React.Ref<HTMLSelectElement>;
}

/** Native select control preserving explicit accessible-name attributes and visible focus rings. */
export const Select: React.FC<SelectProps> = ({
  controlSize = 'md',
  invalid,
  mono = false,
  className = '',
  id,
  'aria-label': ariaLabel,
  'aria-labelledby': ariaLabelledBy,
  title,
  'aria-invalid': ariaInvalid,
  children,
  ref,
  ...rest
}) => {
  const isInvalid = resolveInvalid(invalid, ariaInvalid);
  return (
    <select
      ref={ref}
      id={id}
      aria-label={ariaLabel}
      aria-labelledby={ariaLabelledBy}
      title={title}
      aria-invalid={isInvalid ? 'true' : undefined}
      className={`${CONTROL_HEIGHTS[controlSize]} px-2.5 ${fieldSurfaceClasses(isInvalid, mono, CONTROL_TEXT_SIZES[controlSize])} ${className}`}
      {...rest}
    >
      {children}
    </select>
  );
};

export interface TextareaProps extends React.TextareaHTMLAttributes<HTMLTextAreaElement> {
  invalid?: boolean;
  mono?: boolean;
  ref?: React.Ref<HTMLTextAreaElement>;
}

/** Multi-line textarea aligned with semantic border, shadow, and focus-ring tokens. */
export const Textarea: React.FC<TextareaProps> = ({
  invalid,
  mono = false,
  className = '',
  'aria-invalid': ariaInvalid,
  ref,
  ...rest
}) => {
  const isInvalid = resolveInvalid(invalid, ariaInvalid);
  return (
    <textarea
      ref={ref}
      aria-invalid={isInvalid ? 'true' : undefined}
      className={`px-2.5 py-2 ${fieldSurfaceClasses(isInvalid, mono)} ${className}`}
      {...rest}
    />
  );
};
