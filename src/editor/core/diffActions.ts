import { registerOverlay } from "@/workbench/contributions";
import { registerEditorActions } from "./actions";
import { GotoLineDialog } from "./view/GotoLineDialog";

export function registerDiffActions(): () => void {
  const disposers = [
    registerEditorActions("diff"),
    registerOverlay({ id: "editor.gotoLine", component: GotoLineDialog }),
  ];
  return () => disposers.reverse().forEach((d) => d());
}
