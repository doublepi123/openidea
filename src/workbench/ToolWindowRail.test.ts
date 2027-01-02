import { describe, expect, it } from "vitest";
import { fittingButtons } from "./ToolWindowRail";

/** Where 24px buttons end, 2px apart and 4px below the top; More Actions takes 26px with its gap. */
const ENDS = [28, 54, 80, 106, 132, 158, 184, 210, 236, 262, 288];

describe("fittingButtons", () => {
  it("leaves room for More Actions in a 239px rail with 11 buttons, 2px of it below the last one", () => {
    expect(fittingButtons(ENDS, 237, 26)).toBe(8);
  });

  it("keeps every button of a rail that fits exactly, and makes room for More Actions one pixel below that", () => {
    expect(fittingButtons(ENDS, 288, 26)).toBe(11);
    expect(fittingButtons(ENDS, 287, 26)).toBe(9);
  });

  it("keeps none where only More Actions fits", () => {
    expect(fittingButtons(ENDS, 53, 26)).toBe(0);
    expect(fittingButtons(ENDS, 54, 26)).toBe(1);
  });
});
