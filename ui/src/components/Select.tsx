import { useEffect, useLayoutEffect, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import { Check, ChevronDown } from 'lucide-react';

interface SelectOption {
  value: string;
  label: string;
}

interface SelectProps {
  value: string;
  options: ReadonlyArray<SelectOption>;
  onChange: (value: string) => void;
  placeholder?: string;
  disabled?: boolean;
  className?: string;
  menuAlign?: 'left' | 'right';
  mono?: boolean;
  size?: 'sm' | 'md';
}

interface MenuPosition {
  top: number;
  left?: number;
  right?: number;
  minWidth: number;
  maxHeight: number;
}

export function Select({
  value,
  options,
  onChange,
  placeholder = '',
  disabled = false,
  className = '',
  menuAlign = 'left',
  mono = false,
  size = 'md',
}: SelectProps) {
  const [open, setOpen] = useState(false);
  const [activeIndex, setActiveIndex] = useState(-1);
  const [pos, setPos] = useState<MenuPosition | null>(null);
  const triggerRef = useRef<HTMLButtonElement | null>(null);
  const menuRef = useRef<HTMLDivElement | null>(null);

  const selected = options.find((o) => o.value === value);
  const isDisabled = disabled || options.length === 0;

  const updatePosition = () => {
    const el = triggerRef.current;
    if (!el) return;
    const rect = el.getBoundingClientRect();
    const gap = 4;
    const margin = 8;
    const estimatedHeight = Math.min(240, options.length * 30 + 10);
    const spaceBelow = window.innerHeight - rect.bottom - margin;
    const spaceAbove = rect.top - margin;
    const openUp = spaceBelow < estimatedHeight && spaceAbove > spaceBelow;
    const maxHeight = Math.max(96, Math.min(260, (openUp ? spaceAbove : spaceBelow) - gap));
    const top = openUp
      ? Math.max(margin, rect.top - Math.min(estimatedHeight, maxHeight) - gap)
      : rect.bottom + gap;
    const minWidth = Math.max(rect.width, 108);

    if (menuAlign === 'right') {
      setPos({
        top,
        right: Math.max(margin, window.innerWidth - rect.right),
        minWidth,
        maxHeight,
      });
    } else {
      setPos({
        top,
        left: Math.min(rect.left, Math.max(margin, window.innerWidth - minWidth - margin)),
        minWidth,
        maxHeight,
      });
    }
  };

  useLayoutEffect(() => {
    if (!open) return;
    updatePosition();
    const idx = options.findIndex((o) => o.value === value);
    setActiveIndex(idx >= 0 ? idx : 0);
  }, [open, options.length, value]);

  useEffect(() => {
    if (!open) return;
    const onPointerDown = (e: PointerEvent) => {
      const target = e.target as Node | null;
      if (
        target &&
        (triggerRef.current?.contains(target) || menuRef.current?.contains(target))
      ) {
        return;
      }
      setOpen(false);
    };
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        e.preventDefault();
        setOpen(false);
        triggerRef.current?.focus();
      } else if (e.key === 'ArrowDown') {
        e.preventDefault();
        setActiveIndex((prev) => (prev + 1) % Math.max(1, options.length));
      } else if (e.key === 'ArrowUp') {
        e.preventDefault();
        setActiveIndex((prev) => (prev <= 0 ? options.length - 1 : prev - 1));
      } else if (e.key === 'Enter' || e.key === ' ') {
        e.preventDefault();
        const opt = options[activeIndex];
        if (opt) {
          onChange(opt.value);
          setOpen(false);
          triggerRef.current?.focus();
        }
      }
    };
    const onResize = () => setOpen(false);
    const onScroll = (e: Event) => {
      if (menuRef.current?.contains(e.target as Node | null)) return;
      setOpen(false);
    };

    window.addEventListener('pointerdown', onPointerDown, true);
    window.addEventListener('keydown', onKeyDown);
    window.addEventListener('resize', onResize);
    window.addEventListener('scroll', onScroll, true);
    return () => {
      window.removeEventListener('pointerdown', onPointerDown, true);
      window.removeEventListener('keydown', onKeyDown);
      window.removeEventListener('resize', onResize);
      window.removeEventListener('scroll', onScroll, true);
    };
  }, [open, activeIndex, options, onChange]);

  const padCls = size === 'sm' ? 'px-2.5 py-1 text-[11px] gap-1.5' : 'px-2.5 py-1.5 text-xs gap-2';

  return (
    <>
      <button
        ref={triggerRef}
        type="button"
        disabled={isDisabled}
        aria-haspopup="listbox"
        aria-expanded={open}
        onClick={() => {
          if (!isDisabled) setOpen((prev) => !prev);
        }}
        className={`ln-sub inline-flex items-center justify-between text-left transition-colors outline-none ${padCls} ${
          mono ? 'font-mono' : ''
        } ${isDisabled ? 'opacity-55 cursor-not-allowed' : 'cursor-pointer'} ${className}`}
        style={{
          color: selected ? 'var(--hc-text)' : 'var(--hc-text-subtle)',
          borderColor: open ? 'var(--hc-border-strong)' : undefined,
        }}
      >
        <span className="truncate">{selected ? selected.label : placeholder}</span>
        <ChevronDown
          size={size === 'sm' ? 12 : 13}
          className={`shrink-0 transition-transform duration-150 ${open ? 'rotate-180' : ''}`}
          style={{ color: 'var(--hc-text-subtle)' }}
        />
      </button>

      {open &&
        pos &&
        createPortal(
          <div
            ref={menuRef}
            role="listbox"
            className={`fixed z-[9999] overflow-y-auto rounded-[8px] p-1 select-none ${
              mono ? 'font-mono' : ''
            }`}
            style={{
              top: pos.top,
              left: pos.left,
              right: pos.right,
              minWidth: pos.minWidth,
              maxHeight: pos.maxHeight,
              background: 'var(--hc-card)',
              boxShadow: 'var(--hc-popover-shadow)',
              color: 'var(--hc-text)',
            }}
          >
            {options.map((opt, idx) => {
              const isSelected = opt.value === value;
              const isActive = idx === activeIndex;
              return (
                <button
                  key={`${opt.value}-${idx}`}
                  type="button"
                  role="option"
                  aria-selected={isSelected}
                  onMouseEnter={() => setActiveIndex(idx)}
                  onClick={() => {
                    onChange(opt.value);
                    setOpen(false);
                    triggerRef.current?.focus();
                  }}
                  className={`w-full flex items-center justify-between gap-2.5 rounded-[5px] px-2.5 py-1.5 text-left transition-colors ${
                    size === 'sm' ? 'text-[11px]' : 'text-xs'
                  }`}
                  style={{
                    background: isActive ? 'var(--hc-nav-hover)' : 'transparent',
                    color: isSelected ? 'var(--hc-text)' : 'var(--hc-text-muted)',
                    fontWeight: isSelected ? 500 : 400,
                  }}
                >
                  <span className="truncate">{opt.label}</span>
                  {isSelected && (
                    <Check size={12} className="shrink-0" style={{ color: 'var(--hc-primary)' }} />
                  )}
                </button>
              );
            })}
          </div>,
          document.body,
        )}
    </>
  );
}
