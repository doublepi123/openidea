import { EditorSelection, EditorState } from "@codemirror/state";
import { EditorView } from "@codemirror/view";
import { afterAll, afterEach, beforeAll, expect, it } from "vitest";
import { registerDiffActions } from "@/editor/core/diffActions";
import { registerLspActions } from "@/editor/lsp/actions";
import { executeAction, getAction } from "@/platform/actions";
import { setContext } from "@/platform/context";
import { viewerBase } from "../cm";

const disposers: Array<() => void> = [];
const views: EditorView[] = [];

beforeAll(() => void disposers.push(registerDiffActions(), registerLspActions("diff")));
afterAll(() => disposers.forEach((dispose) => dispose()));
afterEach(() => {
  setContext("diffEditorFocus", false);
  for (const view of views.splice(0)) view.destroy();
});

function pane(doc: string, readOnly = false): EditorView {
  const view = new EditorView({
    parent: document.body,
    state: EditorState.create({
      doc,
      selection: EditorSelection.single(0),
      extensions: viewerBase({ readOnly, findBar: true }),
    }),
  });
  views.push(view);
  view.contentDOM.focus();
  setContext("diffEditorFocus", true);
  return view;
}

it("edits the focused pane in a window without editor tabs", async () => {
  const view = pane("one\ntwo");
  await executeAction("code.duplicateLine");
  expect(view.state.doc.toString()).toBe("one\none\ntwo");
  await executeAction("editor.cloneCaretBelow");
  expect(view.state.selection.ranges).toHaveLength(2);
});

it("leaves a read-only pane as it is", async () => {
  const view = pane("one\ntwo", true);
  await executeAction("code.duplicateLine");
  expect(view.state.doc.toString()).toBe("one\ntwo");
});

it("has Reformat Code, and none of the actions that need editor tabs", () => {
  expect(getAction("code.reformat")).toBeDefined();
  for (const id of [
    "editor.closeTab",
    "editor.splitRight",
    "file.save",
    "editor.increaseFontSize",
    "code.reformatFile",
  ])
    expect(getAction(id), id).toBeUndefined();
});

it("adds carets with the editor's mouse gestures", () => {
  const view = pane("one\ntwo");
  const click = new MouseEvent("mousedown", { ctrlKey: true, metaKey: true });
  // ⌘/Ctrl+click is Go to Declaration, as in the editor; CodeMirror alone would add a caret.
  expect(view.state.facet(EditorView.clickAddsSelectionRange).some((adds) => adds(click))).toBe(false);
  expect(view.state.facet(EditorView.mouseSelectionStyle).length).toBeGreaterThan(0);
});
