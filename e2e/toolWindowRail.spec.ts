import type { Locator, Page } from "@playwright/test";
import { expect, stubDesktop, test } from "./fixtures";

/** The buttons a person sees in the toolbar, from top to bottom. */
const buttonsOf = (rail: Locator) =>
  rail.getByRole("button").evaluateAll((buttons) => buttons.map((button) => button.getAttribute("aria-label")));

const rowsOf = (menu: Locator) => menu.locator('[role="menuitem"], [role="menuitemcheckbox"]').allTextContents();

async function setHeight(page: Page, height: number) {
  await page.evaluate(async (px) => {
    const layout = "/src/workbench/toolwindows/store.ts";
    (await import(/* @vite-ignore */ layout)).setToolWindowSize("bottom", px);
  }, height);
}

async function setCompactMode(page: Page, compactMode: boolean) {
  await page.evaluate(async (compactMode) => {
    const projectPath = "/src/platform/project.ts";
    const { useProject } = await import(/* @vite-ignore */ projectPath);
    const settings = useProject.getState().settings;
    useProject.setState({ settings: { ...settings, appearance: { ...settings?.appearance, compactMode } } });
  }, compactMode);
}

async function showToolWindow(page: Page, id: string) {
  await page.evaluate(async (id) => {
    const layout = "/src/workbench/toolwindows/store.ts";
    (await import(/* @vite-ignore */ layout)).showToolWindow(id, true);
  }, id);
}

async function setViewMode(page: Page, id: string, mode: string) {
  await page.evaluate(
    async ({ id, mode }) => {
      const layout = "/src/workbench/toolwindows/store.ts";
      (await import(/* @vite-ignore */ layout)).setToolWindowViewMode(id, mode);
    },
    { id, mode },
  );
}

async function showTodo(page: Page) {
  await showToolWindow(page, "todo");
  const rail = page.getByRole("toolbar", { name: "TODO actions" });
  return {
    rail,
    more: rail.getByRole("button", { name: "More Actions", exact: true }),
    menu: page.getByRole("menu", { name: "More Actions", exact: true }),
  };
}

const TODO_ACTIONS = [
  "Previous Occurrence",
  "Next Occurrence",
  "Expand All",
  "Collapse All",
  "Filter TODO Items",
  "Match Case",
  "Refresh",
];

test("a vertical toolbar too short for its buttons lists the others in More Actions", async ({ workbench: page }) => {
  const { rail, more, menu } = await showTodo(page);
  await expect.poll(() => buttonsOf(rail)).toEqual(TODO_ACTIONS);

  await setHeight(page, 190);
  await expect(more).toBeVisible();
  expect(await buttonsOf(rail)).toEqual([...TODO_ACTIONS.slice(0, 4), "More Actions"]);
  for (const button of await rail.getByRole("button").all()) await expect(button).toBeInViewport({ ratio: 1 });
  await more.click();
  expect(await rowsOf(menu)).toEqual(["Filter TODO Items", "Match Case", "Refresh"]);
  await menu.getByRole("menuitemcheckbox", { name: "Match Case", checked: true }).click();
  await expect(menu).toBeHidden();
  await more.click();
  await expect(menu.getByRole("menuitemcheckbox", { name: "Match Case", checked: false })).toBeVisible();
  await page.keyboard.press("Escape");

  await setHeight(page, 280);
  await expect(more).toBeHidden();
  expect(await buttonsOf(rail)).toEqual(TODO_ACTIONS);
  await expect(rail.getByRole("button", { name: "Match Case", pressed: false })).toBeInViewport({ ratio: 1 });
});

test("a toolbar in a window of its own lists the buttons without room there, and again once docked", async ({
  workbench: page,
}) => {
  const { rail } = await showTodo(page);
  await expect.poll(() => buttonsOf(rail)).toEqual(TODO_ACTIONS);

  const opened = page.waitForEvent("popup");
  await setViewMode(page, "todo", "window");
  const popup = await opened;
  const own = popup.getByRole("toolbar", { name: "TODO actions" });
  await popup.setViewportSize({ width: 700, height: 500 });
  await expect.poll(() => buttonsOf(own)).toEqual(TODO_ACTIONS);
  await popup.setViewportSize({ width: 700, height: 150 });
  await expect.poll(() => buttonsOf(own)).toEqual([...TODO_ACTIONS.slice(0, 3), "More Actions"]);
  for (const button of await own.getByRole("button").all()) await expect(button).toBeInViewport({ ratio: 1 });

  await setViewMode(page, "todo", "dockPinned");
  await expect.poll(() => buttonsOf(rail)).toEqual(TODO_ACTIONS);
  await setHeight(page, 190);
  await expect.poll(() => buttonsOf(rail)).toEqual([...TODO_ACTIONS.slice(0, 4), "More Actions"]);
});

test("the arrow keys reach More Actions, which takes focus back from its menu and from a hidden button's popup", async ({
  workbench: page,
}) => {
  const { rail, more, menu } = await showTodo(page);
  await setHeight(page, 190);
  await expect(more).toBeVisible();
  await rail.getByRole("button", { name: "Collapse All" }).focus();
  await page.keyboard.press("ArrowDown");
  await expect(more).toBeFocused();
  await page.keyboard.press("ArrowDown");
  await expect(rail.getByRole("button", { name: "Previous Occurrence" })).toBeFocused();
  await page.keyboard.press("End");
  await page.keyboard.press("Enter");
  await expect(menu.getByRole("menuitemcheckbox", { name: "Filter TODO Items" })).toBeFocused();
  await page.keyboard.press("Escape");
  await expect(menu).toBeHidden();
  await expect(more).toBeFocused();

  await page.keyboard.press("Enter");
  await page.keyboard.press("Enter");
  const filters = page.getByRole("menu", { name: "TODO filters" });
  await expect(filters).toBeVisible();
  await expect(menu).toBeHidden();
  // Beside More Actions, 4px away as at a button of its own, once it has faded in.
  const button = (await more.boundingBox())!;
  const distance = async () => {
    const popup = (await filters.locator("xpath=ancestor::*[@data-popup]").boundingBox())!;
    return Math.round(Math.max(button.y - popup.y - popup.height, popup.y - button.y - button.height));
  };
  await expect.poll(distance).toBe(4);
  await page.keyboard.press("Escape");
  await expect(filters).toBeHidden();
  await expect(more).toBeFocused();

  // Focus stays in the toolbar when the button that has it goes.
  await setHeight(page, 280);
  await expect(rail.getByRole("button", { name: "Refresh" })).toBeFocused();
  await setHeight(page, 190);
  await expect(more).toBeFocused();
});

test("Find Usages fits the filters that come with its results at the default height, and lists the last buttons when shorter", async ({
  workbench: page,
}) => {
  await stubDesktop(page);
  /** One usage, in an import that reads the symbol or in a call the server tells nothing about. */
  const find = (read: boolean, open = false) =>
    page.evaluate(
      async ({ read, open }) => {
        const modulePath = "/src/features/code-insight/usages.ts";
        const { useUsages, useUsagesPopup } = await import(/* @vite-ignore */ modulePath);
        const path = "/dev/acme-api/src/orders.ts";
        const text = read ? 'import { orders } from "./orders";' : "total(orders);";
        const col = text.indexOf("orders");
        const usage = { path, line: 0, col, endCol: col + 6, text, access: read ? "read" : undefined };
        const groups = [{ path, usages: [usage] }];
        window.__ipc.handlers.fs_read_text = () => text;
        if (open)
          useUsagesPopup.setState({ open, anchor: { x: 100, y: 150 }, symbol: "orders", loading: false, groups });
        else useUsages.setState((s: { tabs: object[] }) => ({ tabs: s.tabs.map((tab) => ({ ...tab, groups })) }));
      },
      { read, open },
    );
  await find(false, true);
  await page.getByRole("button", { name: "Open in Find Tool Window" }).click();
  const rail = page.getByRole("toolbar", { name: "Usages actions" });
  const more = rail.getByRole("button", { name: "More Actions", exact: true });
  const menu = page.getByRole("menu", { name: "More Actions", exact: true });
  const first = ["Rerun Find Usages", "Previous Occurrence", "Next Occurrence"];
  const last = ["Expand All", "Collapse All", "Export to Text File…"];
  await expect.poll(() => buttonsOf(rail)).toEqual([...first, ...last]);

  await find(true);
  const filters = ["Show read accesses", "Show write accesses", "Show import statements"];
  await expect.poll(() => buttonsOf(rail)).toEqual([...first, ...filters, ...last]);

  await setHeight(page, 260);
  await expect.poll(() => buttonsOf(rail)).toEqual([...first, ...filters, "Expand All", "More Actions"]);
  await more.click();
  await expect(menu.getByRole("menuitem")).toHaveText([/^Collapse All/, "Export to Text File…"]);
  await expect(menu.getByRole("separator")).toHaveCount(1);
  await page.keyboard.press("Escape");

  // The separator before the next button goes with it: More Actions starts where the last button ends.
  await setHeight(page, 275);
  await expect
    .poll(() => buttonsOf(rail))
    .toEqual([...first, ...filters, "Expand All", "Collapse All", "More Actions"]);
  const collapseAll = (await rail.getByRole("button", { name: "Collapse All" }).boundingBox())!;
  expect((await more.boundingBox())!.y).toBe(collapseAll.y + collapseAll.height);

  // Compact mode has smaller buttons, all of which fit.
  await setCompactMode(page, true);
  await expect.poll(() => buttonsOf(rail)).toEqual([...first, ...filters, ...last]);
  await setCompactMode(page, false);
  await expect(more).toBeVisible();

  // The buttons may change while the tool window is hidden.
  await page.keyboard.press("Shift+Escape");
  await expect(rail).toBeHidden();
  await find(false);
  await showToolWindow(page, "usages");
  await expect.poll(() => buttonsOf(rail)).toEqual([...first, ...last]);
});
