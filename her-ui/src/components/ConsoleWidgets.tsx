import React from 'react';
import { Search } from 'lucide-react';
import { TextInput } from './DesignPrimitives';

export const EmptyState: React.FC<{
  icon?: React.ReactNode;
  title: string;
  description?: string;
  action?: React.ReactNode;
}> = ({ icon, title, description, action }) => (
  <div className="flex flex-col items-center justify-center rounded-md border border-dashed border-hairline bg-subtle/40 px-4 py-6 text-center">
    {icon && <div className="mb-2 text-fg-muted">{icon}</div>}
    <div className="text-compact font-medium text-fg">{title}</div>
    {description && (
      <p className="mt-1 max-w-md text-micro leading-relaxed text-fg-muted">
        {description}
      </p>
    )}
    {action && <div className="mt-3">{action}</div>}
  </div>
);

export const SkeletonLines: React.FC<{
  lines?: number;
  className?: string;
}> = ({ lines = 3, className = '' }) => (
  <div className={`space-y-2 ${className}`} aria-busy="true" aria-label="加载中">
    {Array.from({ length: lines }).map((_, idx) => (
      <div
        key={idx}
        className={`h-3 animate-pulse rounded-sm bg-subtle ${
          idx === lines - 1 && lines > 1 ? 'w-2/3' : 'w-full'
        }`}
      />
    ))}
  </div>
);

export const SkeletonRows: React.FC<{
  rows?: number;
  cols?: number;
}> = ({ rows = 4, cols = 5 }) => (
  <>
    {Array.from({ length: rows }).map((_, rIdx) => (
      <tr key={rIdx} aria-busy={rIdx === 0 ? true : undefined} aria-hidden={rIdx > 0 ? true : undefined}>
        {Array.from({ length: cols }).map((__, cIdx) => (
          <td key={cIdx} className="px-3 py-2.5">
            <div className="h-3 animate-pulse rounded-sm bg-subtle" />
          </td>
        ))}
      </tr>
    ))}
  </>
);

export const KeyValueRow: React.FC<{
  label: string;
  value: React.ReactNode;
}> = ({ label, value }) => (
  <div className="flex items-start justify-between gap-3 border-b border-hairline py-1.5 text-compact last:border-b-0">
    <span className="shrink-0 text-fg-muted">{label}</span>
    <span className="min-w-0 break-all text-right text-fg">{value}</span>
  </div>
);

export const SearchInput: React.FC<{
  value: string;
  onChange: (next: string) => void;
  placeholder?: string;
}> = ({ value, onChange, placeholder = '搜索…' }) => (
  <div className="relative">
    <Search className="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-fg-muted" />
    <TextInput
      type="search"
      value={value}
      onChange={(e) => onChange(e.target.value)}
      placeholder={placeholder}
      className="pl-8"
    />
  </div>
);

export function SegmentedControl<T extends string>({
  value,
  onChange,
  options,
  disabled = false,
}: {
  value: T;
  onChange: (next: T) => void;
  options: { value: T; label: string }[];
  disabled?: boolean;
}): React.ReactElement {
  return (
    <div className="inline-flex rounded-md border border-strong bg-subtle p-0.5 text-compact">
      {options.map((opt) => {
        const active = opt.value === value;
        return (
          <button
            key={opt.value}
            type="button"
            disabled={disabled}
            onClick={() => onChange(opt.value)}
            className={`rounded-sm px-2.5 py-1 font-medium transition-[color,background-color,border-color] disabled:cursor-not-allowed disabled:opacity-50 ${
              active
                ? 'bg-surface text-fg shadow-control'
                : 'text-fg-secondary hover:text-fg'
            }`}
          >
            {opt.label}
          </button>
        );
      })}
    </div>
  );
}
