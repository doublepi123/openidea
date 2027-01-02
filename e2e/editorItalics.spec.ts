import { expect, test } from "@playwright/test";

test("Disable editor italics follows open views and restores the current scheme", async ({ page }) => {
  await page.goto("/e2e/editorItalics.html");
  const apply = (disabled: boolean, scheme: string) =>
    page.evaluate(
      async ({ disabled, scheme }) => {
        const path = "/e2e/editorItalics.fixture.ts";
        (await import(/* @vite-ignore */ path)).apply(disabled, scheme);
      },
      { disabled, scheme },
    );
  const comment = page.locator("#python .cm-line").first().locator("span").first();
  const caret = page.locator("#python .cm-cursor-primary");
  const checkCaret = async () => {
    const end = await comment.evaluate((el) => el.getBoundingClientRect().right);
    await expect.poll(async () => Math.abs((await caret.boundingBox())!.x - end)).toBeLessThan(2);
    return end;
  };
  const checkStyles = async (style: string) => {
    for (const token of [
      comment,
      page.locator(".cm-sem-python-docstring"),
      page.locator(".cm-sem-python-builtin"),
      page.locator("#markdown .cm-line span").filter({ hasText: "word" }).last(),
      page.getByText("mark", { exact: true }),
      page.locator(".cm-rainbow-bracket-1"),
      page.locator(".cm-sem-rainbow-1"),
      page.locator(".cm-lintRange-error"),
    ]) {
      await expect(token).toHaveCSS("font-style", style);
    }
    const label = page.locator('[data-label="hint"]');
    expect(await label.evaluate((el) => getComputedStyle(el, "::before").fontStyle)).toBe(style);
    await expect(comment).toHaveCSS("font-weight", "700");
    await expect(comment).toHaveCSS("color", "rgb(68, 102, 136)");
    await expect(comment).toHaveCSS("text-decoration-line", "underline");
    await expect(page.getByText("Outside the editor")).toHaveCSS("font-style", "italic");
  };

  await checkStyles("italic");
  const before = await checkCaret();
  await apply(true, "light");
  await checkStyles("normal");
  expect(await checkCaret()).toBeGreaterThan(before + 10);
  await apply(false, "light");
  await checkStyles("italic");
  expect(await checkCaret()).toBeCloseTo(before);

  await apply(true, "light");
  await page.locator("html").evaluate((el) => (el.dataset.theme = "dark"));
  await apply(true, "dark");
  await checkStyles("normal");
  await page.locator("html").evaluate((el) => (el.dataset.pluginTheme = "test/night"));
  await apply(true, "plugin");
  await expect(comment).toHaveCSS("color", "rgb(153, 102, 51)");
  await expect(comment).toHaveCSS("font-style", "normal");
  await apply(false, "plugin");
  await expect(comment).toHaveCSS("font-style", "italic");
});
