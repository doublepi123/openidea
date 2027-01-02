import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";

const answer = vi.hoisted(() => vi.fn(async () => undefined));
vi.mock("@/platform/ipc", async (original) => ({
  ...(await original<typeof import("@/platform/ipc")>()),
  commands: { sshAskpassAnswer: answer },
}));
import { setLocale } from "@/platform/i18n";
import { dropAskpass, enqueueAskpass, useAskpass } from "./askpass";
import { AskpassHost } from "./AskpassDialog";

const prompt = "Allow the dev container of Harbor to use your Git logins? It asks for github.com now.";

beforeEach(async () => {
  answer.mockClear();
  useAskpass.setState({ queue: [{ id: 7, prompt, kind: "allow", remember: false }] });
  render(<AskpassHost />);
  await screen.findByRole("dialog");
});
afterEach(cleanup);

it("asks before a dev container gets the Git logins and says what that means", () => {
  expect(screen.getByRole("dialog").textContent).toContain(prompt);
  expect(screen.getByRole("dialog").textContent).toContain("can get your login for any Git server");
  fireEvent.click(screen.getByRole("button", { name: "Allow" }));
  expect(answer).toHaveBeenCalledExactlyOnceWith(7, "yes", false);
});

it("takes no Enter meant for the terminal as a yes", () => {
  expect(document.activeElement?.textContent).toBe(prompt);
  expect(document.activeElement?.closest("button")).toBeNull();
  fireEvent.keyDown(document.activeElement!, { key: "Enter" });
  expect(answer).not.toHaveBeenCalled();
  fireEvent.click(screen.getByRole("button", { name: "Don't Allow" }));
  expect(answer).toHaveBeenCalledExactlyOnceWith(7, "no", false);
});

it("asks for the SSH keys with the server or program that set it off, in every language", async () => {
  const ask = (rest: string) =>
    act(() =>
      useAskpass.setState({
        queue: [{ id: 9, prompt: `Allow the dev container of Harbor to use ${rest}`, kind: "allow", remember: false }],
      }),
    );
  ask("your SSH keys? ssh asked for them to connect to github.com.");
  const dialog = () => screen.getByRole("dialog").textContent;
  expect(dialog()).toContain("SSH Keys");
  expect(dialog()).toContain(
    "Allow the dev container of Harbor to use your SSH keys? ssh asked for them to connect to github.com.",
  );
  expect(dialog()).toContain("If it failed, choose Allow and try again.");
  expect(dialog()).toContain("The keys stay on your computer.");
  ask("your SSH keys? ssh-add asked for them.");
  expect(dialog()).toContain("ssh-add asked for them.");
  await setLocale("zh");
  try {
    expect(dialog()).toContain("SSH 密钥");
    expect(dialog()).toContain("ssh-add");
    expect(dialog()).not.toContain("登录信息");
  } finally {
    await setLocale("en");
  }
});

it("shows what somebody waits for before the SSH keys, which nobody waits for, and loses neither", () => {
  const keys = "Allow the dev container of Harbor to use your SSH keys? ssh asked for them.";
  const dialog = () => screen.getByRole("dialog").textContent;
  act(() => useAskpass.setState({ queue: [] }));
  act(() => enqueueAskpass({ id: 1, prompt: keys, kind: "allow", remember: false }));
  expect(dialog()).toContain(keys);
  act(() => enqueueAskpass({ id: 2, prompt, kind: "allow", remember: false }));
  act(() => enqueueAskpass({ id: 3, prompt: "Password:", kind: "secret", remember: false }));
  expect(dialog()).toContain(prompt);
  fireEvent.click(screen.getByRole("button", { name: "Allow" }));
  expect(dialog()).toContain("Password:");
  act(() => dropAskpass(3));
  expect(dialog()).toContain(keys);
  fireEvent.click(screen.getByRole("button", { name: "Don't Allow" }));
  expect(screen.queryByRole("dialog")).toBeNull();
  expect(answer.mock.calls).toEqual([
    [2, "yes", false],
    [1, "no", false],
  ]);
});

it("decides nothing when it is closed", () => {
  fireEvent.keyDown(screen.getByRole("dialog"), { key: "Escape" });
  expect(answer).toHaveBeenCalledExactlyOnceWith(7, null, true);
});

it("keeps the project's name in every language", async () => {
  // `dev` is a word of the catalog.
  await setLocale("zh");
  try {
    act(() =>
      useAskpass.setState({
        queue: [{ id: 8, prompt: prompt.replace("Harbor", "dev"), kind: "allow", remember: false }],
      }),
    );
    expect(screen.getByText(/github\.com/).textContent).toContain("dev");
  } finally {
    await setLocale("en");
  }
});
