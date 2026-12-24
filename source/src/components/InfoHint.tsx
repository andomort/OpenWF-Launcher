import { useEffect, useId, useLayoutEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";

interface InfoHintProps {
  text: string;
  label?: string;
}

interface TooltipPosition {
  left: number;
  top: number;
  visible: boolean;
}

/**
 * A small, keyboard-accessible help affordance for a nearby launcher option.
 * The tooltip is rendered in a body portal so neither the table nor the details
 * pane can clip it, then clamped to the visible viewport after measuring.
 */
export function InfoHint({ text, label = "More information" }: InfoHintProps) {
  const [open, setOpen] = useState(false);
  const [position, setPosition] = useState<TooltipPosition>({ left: 0, top: 0, visible: false });
  const triggerRef = useRef<HTMLButtonElement>(null);
  const tooltipRef = useRef<HTMLDivElement>(null);
  const tooltipId = useId();

  function show() {
    setOpen(true);
    window.dispatchEvent(new CustomEvent("openwf-info-hint-open", { detail: tooltipId }));
  }

  useEffect(() => {
    if (!open) return;
    const closeOtherHint = (event: Event) => {
      if ((event as CustomEvent<string>).detail !== tooltipId) setOpen(false);
    };
    window.addEventListener("openwf-info-hint-open", closeOtherHint);
    return () => window.removeEventListener("openwf-info-hint-open", closeOtherHint);
  }, [open, tooltipId]);

  useLayoutEffect(() => {
    if (!open) return;
    const updatePosition = () => {
      const trigger = triggerRef.current;
      const tooltip = tooltipRef.current;
      if (!trigger || !tooltip) return;
      const triggerRect = trigger.getBoundingClientRect();
      const tooltipRect = tooltip.getBoundingClientRect();
      const viewportWidth = document.documentElement.clientWidth || window.innerWidth;
      const viewportHeight = document.documentElement.clientHeight || window.innerHeight;
      const margin = 8;
      const gap = 8;
      const maxLeft = Math.max(margin, viewportWidth - tooltipRect.width - margin);
      const left = Math.min(
        Math.max(triggerRect.left + triggerRect.width / 2 - tooltipRect.width / 2, margin),
        maxLeft,
      );
      let top = triggerRect.bottom + gap;
      if (top + tooltipRect.height > viewportHeight - margin) {
        top = Math.max(margin, triggerRect.top - tooltipRect.height - gap);
      }
      setPosition({ left: Math.round(left), top: Math.round(top), visible: true });
    };
    updatePosition();
    window.addEventListener("resize", updatePosition);
    window.addEventListener("scroll", updatePosition, true);
    return () => {
      window.removeEventListener("resize", updatePosition);
      window.removeEventListener("scroll", updatePosition, true);
    };
  }, [open, text]);

  useEffect(() => {
    if (!open) return;
    const closeOnEscape = (event: KeyboardEvent) => {
      if (event.key === "Escape") setOpen(false);
    };
    document.addEventListener("keydown", closeOnEscape);
    return () => document.removeEventListener("keydown", closeOnEscape);
  }, [open]);

  return (
    <span className="info-hint">
      <button
        ref={triggerRef}
        type="button"
        className="info-hint-trigger"
        aria-label={label}
        aria-describedby={open ? tooltipId : undefined}
        onClick={(event) => {
          event.preventDefault();
          event.stopPropagation();
        }}
        onMouseEnter={show}
        onMouseLeave={() => setOpen(false)}
        onFocus={show}
        onBlur={() => setOpen(false)}
        onKeyDown={(event) => {
          if (event.key === "Escape") {
            setOpen(false);
          }
        }}
      >
        <span aria-hidden="true">?</span>
      </button>
      {open
        ? createPortal(
            <div
              ref={tooltipRef}
              id={tooltipId}
              role="tooltip"
              className="info-hint-tooltip"
              style={{
                left: position.left,
                top: position.top,
                visibility: position.visible ? "visible" : "hidden",
              }}
            >
              {text}
            </div>,
            document.body,
          )
        : null}
    </span>
  );
}
