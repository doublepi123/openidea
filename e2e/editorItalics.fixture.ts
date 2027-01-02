import "../src/styles/global.css";
import { syntaxHighlighting } from "@codemirror/language";
import { EditorState } from "@codemirror/state";
import { Decoration, drawSelection, EditorView } from "@codemirror/view";
import { installColorScheme } from "../src/editor/core/colorSchemeRuntime";
import { openideaHighlightStyle } from "../src/editor/core/cm/highlight";
import { findLanguageDescription, languageAttribute, loadSupport } from "../src/editor/core/cm/languages";
import { markdownSupport } from "../src/editor/core/cm/markdown";
import { openideaTheme } from "../src/editor/core/cm/theme";
import { diagnosticsExtension } from "../src/editor/lsp/diagnostics";
import { lspDoc } from "../src/editor/lsp/lsp";
import { semanticExtension } from "../src/editor/lsp/semantic";
import { lspTheme } from "../src/editor/lsp/theme";
import { decorationExtension, setPluginDecorations } from "../src/features/plugins/decorations";
import type { Settings } from "../src/platform/ipc";
import { useProject } from "../src/platform/project";
import { addContributedScheme, pluginSchemeRef } from "../src/platform/themes";

await Promise.all([document.fonts.load("700 13px TestCode"), document.fonts.load("italic 700 13px TestCode")]);

const plugin = pluginSchemeRef("test", "night");
addContributedScheme({
  id: plugin,
  label: "Night",
  kind: "dark",
  tokens: { "--syn-comment": "#996633", "--syn-comment-italic": "italic" },
});
const attributes = {
  lineComment: { italic: true, foreground: "#446688", bold: true, effect: "underline" },
  pyDocstring: { italic: true },
  pyBuiltin: { italic: true },
  error: { italic: true },
  bracket1: { italic: true },
  semantic1: { italic: true },
};
export function apply(disableItalics: boolean, scheme: string) {
  useProject.setState({
    settings: {
      editor: {
        disableItalics,
        colorScheme: scheme === "plugin" ? plugin : scheme,
        colorOverrides: { light: attributes, dark: attributes },
      },
    } as unknown as Settings,
  });
}
document.documentElement.dataset.theme = "light";
apply(false, "light");
installColorScheme();

const ctx = { doc: 1, path: "/demo.py", language: "python", uiMode: "Python", readOnly: false };
const python = findLanguageDescription(ctx.uiMode, ctx.path)!;
const comment = "# iiiiiiiiiiiii";
const view = new EditorView({
  parent: document.getElementById("python")!,
  doc: `${comment}\n"""Documentation"""\nprint(1)`,
  selection: { anchor: comment.length },
  extensions: [
    openideaTheme,
    drawSelection(),
    EditorView.contentAttributes.of({ style: "font-family: TestCode" }),
    (await loadSupport(python))!,
    languageAttribute(python),
    syntaxHighlighting(openideaHighlightStyle),
    lspDoc.of(ctx),
    lspTheme,
    semanticExtension(),
  ],
});
view.focus();

const range = { start: { line: 1, col: 0 }, end: { line: 1, col: 4 } };
const item = {
  range,
  style: "highlight",
  font: { style: "italic" as const },
  hover: null,
  after: null,
  markdownHover: null,
};
const end = { line: 1, col: 14 };
const label = { ...item, label: "hint", range: { start: end, end } };
const path = "/demo.md";
setPluginDecorations("test", [{ root: "/", path, setId: "test", tree: false, file: null, items: [item, label] }]);
new EditorView({
  parent: document.getElementById("markdown")!,
  doc: "*word*\nmark (x) error",
  extensions: [
    EditorState.readOnly.of(true),
    EditorView.editable.of(false),
    openideaTheme,
    markdownSupport(() => null),
    syntaxHighlighting(openideaHighlightStyle),
    lspTheme,
    diagnosticsExtension(),
    decorationExtension({ ...ctx, path, language: "markdown", uiMode: "Markdown", readOnly: true }),
    EditorView.decorations.of(
      Decoration.set([
        Decoration.mark({ class: "cm-rainbow-bracket-1" }).range(12, 13),
        Decoration.mark({ class: "cm-sem-rainbow-1" }).range(13, 14),
        Decoration.mark({ class: "cm-lintRange-error" }).range(16, 21),
      ]),
    ),
  ],
});
