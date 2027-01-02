/** The button of a narrow toolbar whose menu holds the actions that do not fit. */
import { useRef, useState, type HTMLAttributes } from "react";
import { tx } from "@/platform/i18n";
import { IconButton, Menu, type MenuItem, type MenuProps } from "@/ui";

interface MoreActionsProps extends HTMLAttributes<HTMLButtonElement> {
  items: MenuItem[];
  placement?: MenuProps["placement"];
}

export function MoreActions({ items, placement = "bottom-end", ...button }: MoreActionsProps) {
  const anchor = useRef<HTMLButtonElement>(null);
  const [open, setOpen] = useState(false);
  return (
    <>
      <IconButton
        {...button}
        ref={anchor}
        icon="more"
        title="More Actions"
        size="small"
        aria-haspopup="menu"
        aria-expanded={open}
        onClick={() => setOpen((value) => !value)}
      />
      <Menu
        anchor={anchor}
        open={open}
        onClose={() => setOpen(false)}
        placement={placement}
        aria-label={tx("More Actions")}
        items={items}
      />
    </>
  );
}
