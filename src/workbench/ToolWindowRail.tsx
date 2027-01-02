/** A tool window's vertical toolbar, which ends with More Actions when it is too short for its buttons. */
import { useContext, useLayoutEffect, useRef, useState, type RefObject } from "react";
import { flushSync } from "react-dom";
import { OVERFLOW, Toolbar, type MenuItem, type ToolbarProps } from "@/ui";
import { PopupDocument } from "@/ui/popupDocument";
import { MoreActions } from "./MoreActions";

const NONE: MenuItem[] = [];
/** The attributes a menu row is made from. */
const SHOWN = [
  "disabled",
  "aria-disabled",
  "aria-pressed",
  "aria-label",
  "aria-keyshortcuts",
  "data-tooltip",
  "data-icon",
];

/**
 * How many buttons fit in `room` pixels: all of them, or those that leave `more` pixels for the
 * More Actions button. `ends` is where each button ends while none is hidden.
 */
export function fittingButtons(ends: readonly number[], room: number, more: number): number {
  if (!ends.length || ends[ends.length - 1]! <= room) return ends.length;
  return ends.filter((end) => end + more <= room).length;
}

/** The menu row of a button without room. Its texts are already in the user's language. */
function menuItem(button: HTMLButtonElement): MenuItem {
  const label = button.getAttribute("aria-label") ?? button.textContent;
  const pressed = button.getAttribute("aria-pressed");
  const { tooltip, icon } = button.dataset;
  return {
    label,
    verbatim: true,
    icon,
    shortcut: button.getAttribute("aria-keyshortcuts") ?? undefined,
    checked: pressed === null ? undefined : pressed === "true",
    disabled: button.disabled || button.getAttribute("aria-disabled") === "true",
    hint: tooltip === label ? undefined : tooltip,
    run: () => {
      // The menu closes and gives focus back first: the button may open a popup, which returns it there.
      flushSync(() => {});
      button.click();
    },
  };
}

/** A rail's buttons and where they are while none is hidden. */
function measure(el: HTMLElement) {
  // Buttons, separators and groups, without what is inside a button and the rail's own More Actions.
  const parts = [...el.querySelectorAll(":not([data-more-actions])")].filter(
    (part) => !part.parentElement!.closest("button"),
  );
  for (const part of parts) part.removeAttribute(OVERFLOW);
  const buttons = parts.filter((part): part is HTMLButtonElement => part.matches("button"));
  const { top } = el.getBoundingClientRect();
  const boxes = buttons.map((button) => button.getBoundingClientRect());
  const style = getComputedStyle(el);
  const gap = Number.parseFloat(style.rowGap) || 0;
  return {
    parts,
    buttons,
    gap,
    padding: Number.parseFloat(style.paddingBottom) || 0,
    size: boxes[0]?.height ?? 0,
    ends: boxes.map((box) => box.bottom - top),
    /** Whether a separator comes before the button: a view draws it as an element or as part of a group. */
    separated: boxes.map((box, i) => i > 0 && box.top - boxes[i - 1]!.bottom > gap + 1),
  };
}

/**
 * Keeps the first buttons that fit and returns the others as the items of a More Actions menu. Like
 * `Toolbar`'s arrow keys it works on the DOM, so a view's controls need nothing. A button without
 * room stays in the page, hidden where More Actions is: its menu row clicks it, and a popup of its
 * own opens there.
 */
function useOverflow(root: RefObject<HTMLElement | null>, enabled: boolean): MenuItem[] {
  const [items, setItems] = useState(NONE);
  const popupDocument = useContext(PopupDocument);

  useLayoutEffect(() => {
    if (!enabled) return;
    const el = root.current!;
    let bar = measure(el);
    let shown = bar.buttons.length;
    /** The buttons changed while the tool window was hidden, where nothing can be measured. */
    let stale = false;

    const height = () => el.getBoundingClientRect().height;
    const fitting = () => fittingButtons(bar.ends, height() - bar.padding, bar.size + bar.gap);
    const show = () => {
      const { parts, buttons, ends, separated, size, gap } = bar;
      shown = fitting();
      const last = buttons[shown - 1];
      const hidden = buttons.slice(shown);
      for (const part of parts) {
        const follows = !last || last.compareDocumentPosition(part) & Node.DOCUMENT_POSITION_FOLLOWING;
        part.toggleAttribute(OVERFLOW, hidden.length > 0 && !!follows);
      }
      if (!hidden.length) return setItems(NONE);
      el.style.setProperty("--more-actions-top", `${last ? ends[shown - 1]! + gap : ends[0]! - size}px`);
      setItems(
        hidden.flatMap((button, i) => [
          ...(separated[shown + i] ? [{ kind: "separator" } as const] : []),
          menuItem(button),
        ]),
      );
    };
    /** `show` in an observer: done before the browser paints, and focus on a button that goes moves to the last one. */
    const update = () => {
      const focused = el.ownerDocument.activeElement;
      const inside = el.contains(focused);
      flushSync(show);
      if (inside && (!focused!.isConnected || focused!.hasAttribute(OVERFLOW)))
        [...el.querySelectorAll<HTMLElement>(`button:enabled:not([${OVERFLOW}])`)]
          .at(-1)
          ?.focus({ preventScroll: true });
    };

    // An observer reports when its own window draws, so a detached tool window needs that window's.
    const Observer = popupDocument?.defaultView?.ResizeObserver ?? ResizeObserver;
    const resizes = new Observer(() => {
      // A hidden tool window keeps what it shows.
      if (!height()) return;
      // Compact mode gives the buttons another size.
      if (stale || (bar.buttons[0]?.getBoundingClientRect().height ?? 0) !== bar.size) remeasure();
      else if (fitting() !== shown) update();
    });
    let first: Element | undefined;
    const observeFirst = () => {
      if (first === bar.buttons[0]) return;
      if (first) resizes.unobserve(first);
      first = bar.buttons[0];
      if (first) resizes.observe(first);
    };
    const remeasure = () => {
      stale = false;
      bar = measure(el);
      observeFirst();
      update();
    };
    const changes = new MutationObserver((records) => {
      if (!height()) stale = true;
      else if (records.some((r) => r.type === "childList" && !(r.target as Element).closest("button"))) remeasure();
      // While every button shows, a toggled or disabled one changes nothing here.
      else if (shown < bar.buttons.length) update();
    });

    if (height()) show();
    resizes.observe(el);
    observeFirst();
    changes.observe(el, { childList: true, subtree: true, attributes: true, attributeFilter: SHOWN });
    return () => {
      resizes.disconnect();
      changes.disconnect();
      for (const part of bar.parts) part.removeAttribute(OVERFLOW);
    };
  }, [root, enabled, popupDocument]);

  return enabled ? items : NONE;
}

/** The `Toolbar` of a `toolWindowRail`. A view that also has a horizontal layout passes the `orientation`. */
export function ToolWindowRail({ orientation = "vertical", children, ...rest }: ToolbarProps) {
  const root = useRef<HTMLDivElement>(null);
  const overflow = useOverflow(root, orientation === "vertical");
  return (
    <Toolbar ref={root} orientation={orientation} {...rest}>
      {children}
      {overflow.length > 0 && <MoreActions data-more-actions="" items={overflow} placement="bottom-start" />}
    </Toolbar>
  );
}
