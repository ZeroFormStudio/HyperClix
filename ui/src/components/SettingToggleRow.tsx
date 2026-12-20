interface SwitchProps {
  checked: boolean;
  onToggle: () => void;
  disabled?: boolean;
  ariaLabel?: string;
}

export function Switch({ checked, onToggle, disabled, ariaLabel }: SwitchProps) {
  return (
    <button
      type="button"
      role="switch"
      aria-checked={checked}
      aria-label={ariaLabel}
      disabled={disabled}
      data-on={checked}
      onClick={onToggle}
      className="ln-switch shrink-0"
    />
  );
}

interface SettingToggleRowProps {
  title: string;
  description?: string;
  warning?: string;
  checked: boolean;
  onToggle: () => void;
  disabled?: boolean;
  className?: string;
  titleClassName?: string;
}

export function SettingToggleRow({
  title,
  description,
  warning,
  checked,
  onToggle,
  disabled,
  className = 'p-3.5',
  titleClassName = 'font-medium',
}: SettingToggleRowProps) {
  return (
    <div className={`${className} flex items-center justify-between gap-4`}>
      {description || warning ? (
        <div className="min-w-0">
          <div className={titleClassName}>{title}</div>
          {description && (
            <div className="text-[11px] mt-0.5" style={{ color: 'var(--hc-text-subtle)' }}>
              {description}
            </div>
          )}
          {warning && (
            <div className="text-[11px] mt-0.5" style={{ color: 'var(--hc-warning)' }}>
              {warning}
            </div>
          )}
        </div>
      ) : (
        <span className={titleClassName}>{title}</span>
      )}
      <Switch checked={checked} onToggle={onToggle} disabled={disabled} ariaLabel={title} />
    </div>
  );
}
