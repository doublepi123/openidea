import type { AgentTask } from "../src/bindings";
import { expect, test } from "./fixtures";

const task: AgentTask = {
  id: "composer-scrollbar-wrap",
  title: "Composer scrollbar",
  provider: "codex",
  status: "running",
  isolation: "local",
  model: null,
  cwd: "/dev/acme-api",
  branch: null,
  base: null,
  baseCommit: null,
  error: null,
  createdMs: 0,
  updatedMs: 0,
  config: [],
  commands: [],
  usage: null,
  queue: [],
};

/** More lines than the message box shows at once. */
const LONG = Array.from({ length: 30 }, (_, i) => `line ${i}`).join("\n");

// The scrollbar must not narrow the text: a placeholder or message that only just fits would wrap
// while it shows and unwrap once it hides, and the box would keep changing its height.
test("the message box keeps its wrapping and height when its scrollbar comes and goes", async ({ workbench: page }) => {
  await page.evaluate(async (task) => {
    const storePath = "/src/features/agents/store.ts";
    const store = await import(storePath);
    store.useAgents.setState({
      loaded: true,
      error: null,
      tasks: new Map([[task.id, task]]),
      entries: new Map([[task.id, []]]),
      sessionLocation: "editor",
    });
    store.openTask(task.id);
  }, task);
  const composer = page.locator("[data-agent-composer]");
  const input = composer.locator(".cm-content");
  const placeholder = composer.locator(".cm-placeholder");
  await expect(placeholder).toContainText("Queue a message for when the agent is done");

  // The placeholder fits on its line with less to spare than the scrollbar is wide.
  await composer.evaluate((el) => {
    el.style.width = "1000px";
    const free =
      el.querySelector(".cm-line")!.getBoundingClientRect().width -
      el.querySelector(".cm-placeholder")!.getBoundingClientRect().width;
    el.style.width = `${Math.ceil(1000 - free) + 4}px`;
  });
  const measure = () =>
    composer.evaluate((el) => {
      const scroller = el.querySelector<HTMLElement>(".cm-scroller")!;
      return {
        height: el.getBoundingClientRect().height,
        width: el.querySelector(".cm-content")!.getBoundingClientRect().width,
        scrolls: scroller.scrollHeight > scroller.clientHeight,
      };
    });
  const empty = await measure();
  expect(empty.scrolls).toBe(false);

  await input.fill(LONG);
  await expect.poll(async () => (await measure()).scrolls).toBe(true);
  expect((await measure()).width).toBe(empty.width);

  await input.fill("");
  await expect(placeholder).toBeVisible();
  expect(await measure()).toEqual(empty);
});
