import React, { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { Check, ChevronDown } from "lucide-react";

export interface ZingSelectProps {
  value: string;
  onChange: (event: { target: { value: string } }) => void;
  disabled?: boolean;
  className?: string;
  title?: string;
  id?: string;
  "aria-label"?: string;
  children: React.ReactNode;
}

interface ParsedOption {
  value: string;
  label: React.ReactNode;
  disabled: boolean;
  className?: string;
}

function collectOptions(nodes: React.ReactNode, out: ParsedOption[]): void {
  React.Children.forEach(nodes, (child) => {
    if (!React.isValidElement(child)) return;
    if (child.type === React.Fragment) {
      collectOptions((child.props as { children?: React.ReactNode }).children, out);
      return;
    }
    if (typeof child.type === "string" && child.type === "option") {
      const props = child.props as {
        value?: string | number;
        disabled?: boolean;
        className?: string;
        children?: React.ReactNode;
      };
      const val = props.value !== undefined ? String(props.value) : String(props.children ?? "");
      out.push({
        value: val,
        label: props.children,
        disabled: Boolean(props.disabled),
        className: props.className,
      });
    }
  });
}

export const ZingSelect: React.FC<ZingSelectProps> = ({
  value,
  onChange,
  disabled = false,
  className = "",
  title,
  id,
  "aria-label": ariaLabel,
  children,
}) => {
  const [open, setOpen] = useState(false);
  const [menuStyle, setMenuStyle] = useState<React.CSSProperties>({});
  const triggerRef = useRef<HTMLButtonElement | null>(null);
  const menuRef = useRef<HTMLDivElement | null>(null);

  const options = useMemo(() => {
    const out: ParsedOption[] = [];
    collectOptions(children, out);
    return out;
  }, [children]);

  const selectedOption = useMemo(
    () => options.find((o) => o.value === value) ?? options[0] ?? null,
    [options, value]
  );

  const updatePosition = () => {
    const el = triggerRef.current;
    if (!el || typeof window === "undefined") return;
    const rect = el.getBoundingClientRect();
    const spaceBelow = window.innerHeight - rect.bottom - 10;
    const spaceAbove = rect.top - 10;
    const openUp = spaceBelow < 160 && spaceAbove > spaceBelow;
    const maxH = Math.min(260, Math.max(96, openUp ? spaceAbove : spaceBelow));
    const minW = Math.max(120, rect.width);
    const maxW = Math.min(window.innerWidth - 16, Math.max(rect.width, 360));
    const left = Math.max(8, Math.min(rect.left, window.innerWidth - minW - 8));

    setMenuStyle({
      left,
      minWidth: minW,
      maxWidth: maxW,
      maxHeight: maxH,
      ...(openUp
        ? { bottom: Math.max(8, window.innerHeight - rect.top + 4) }
        : { top: Math.min(window.innerHeight - 40, rect.bottom + 4) }),
    });
  };

  useLayoutEffect(() => {
    if (!open) return;
    updatePosition();
  }, [open, options.length]);

  useEffect(() => {
    if (!open) return;

    const handleMouseDown = (ev: MouseEvent) => {
      const target = ev.target as Node | null;
      if (!target) return;
      if (triggerRef.current?.contains(target) || menuRef.current?.contains(target)) {
        return;
      }
      setOpen(false);
    };

    const handleKeyDown = (ev: KeyboardEvent) => {
      if (ev.key === "Escape") {
        ev.preventDefault();
        ev.stopPropagation();
        setOpen(false);
        triggerRef.current?.focus();
        return;
      }
      if (ev.key === "ArrowDown" || ev.key === "ArrowUp") {
        ev.preventDefault();
        const enabled = options.filter((o) => !o.disabled);
        if (enabled.length === 0) return;
        const idx = enabled.findIndex((o) => o.value === value);
        const delta = ev.key === "ArrowDown" ? 1 : -1;
        const nextIdx = idx < 0 ? 0 : (idx + delta + enabled.length) % enabled.length;
        onChange({ target: { value: enabled[nextIdx].value } });
      }
    };

    const handleScrollOrResize = (ev: Event) => {
      if (ev.type === "scroll" && menuRef.current?.contains(ev.target as Node | null)) {
        return;
      }
      updatePosition();
    };

    window.addEventListener("mousedown", handleMouseDown, true);
    window.addEventListener("keydown", handleKeyDown, true);
    window.addEventListener("resize", handleScrollOrResize);
    window.addEventListener("scroll", handleScrollOrResize, true);
    return () => {
      window.removeEventListener("mousedown", handleMouseDown, true);
      window.removeEventListener("keydown", handleKeyDown, true);
      window.removeEventListener("resize", handleScrollOrResize);
      window.removeEventListener("scroll", handleScrollOrResize, true);
    };
  }, [open, options, value, onChange]);

  const handleTriggerKeyDown = (ev: React.KeyboardEvent<HTMLButtonElement>) => {
    if (disabled) return;
    if (ev.key === "ArrowDown" || ev.key === "ArrowUp") {
      ev.preventDefault();
      if (!open) {
        setOpen(true);
      }
    }
  };

  return (
    <>
      <button
        ref={triggerRef}
        id={id}
        type="button"
        role="combobox"
        aria-expanded={open}
        aria-haspopup="listbox"
        aria-label={ariaLabel}
        title={title}
        disabled={disabled}
        onClick={() => {
          if (!disabled) setOpen((prev) => !prev);
        }}
        onKeyDown={handleTriggerKeyDown}
        className={`flex items-center justify-between gap-2 text-start transition-colors ${
          disabled ? "cursor-not-allowed opacity-50" : "cursor-pointer"
        } ${className}`}
      >
        <span className="min-w-0 flex-1 truncate">
          {selectedOption ? selectedOption.label : ""}
        </span>
        <ChevronDown
          className={`h-3.5 w-3.5 shrink-0 text-[var(--text-muted)] transition-transform duration-150 ${
            open ? "rotate-180" : ""
          }`}
          strokeWidth={1.7}
        />
      </button>

      {open &&
        typeof document !== "undefined" &&
        createPortal(
          <div
            ref={menuRef}
            role="listbox"
            style={menuStyle}
            className="zing-popover fixed z-[80] overflow-y-auto rounded-xl p-1 text-[12px]"
          >
            {options.map((opt, idx) => {
              const selected = opt.value === value;
              return (
                <button
                  key={`${opt.value}-${idx}`}
                  type="button"
                  role="option"
                  aria-selected={selected}
                  disabled={opt.disabled}
                  onClick={() => {
                    if (opt.disabled) return;
                    onChange({ target: { value: opt.value } });
                    setOpen(false);
                    triggerRef.current?.focus();
                  }}
                  className={`flex w-full items-center justify-between gap-2 rounded-lg px-2.5 py-1.5 text-start text-[12px] transition-colors ${
                    opt.disabled
                      ? "cursor-not-allowed text-[var(--text-muted)] opacity-40"
                      : selected
                      ? "bg-[var(--accent-soft)] font-medium text-[var(--text-primary)]"
                      : "text-[var(--text-primary)] hover:bg-[var(--surface-row-hover)]"
                  } ${opt.className ?? ""}`}
                >
                  <span className="min-w-0 flex-1 truncate">{opt.label}</span>
                  {selected && (
                    <Check className="h-3.5 w-3.5 shrink-0 text-[var(--accent)]" strokeWidth={2} />
                  )}
                </button>
              );
            })}
          </div>,
          document.body
        )}
    </>
  );
};
