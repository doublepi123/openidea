/**
 * The text actions of the diff panes in a window without editor tabs (Show Diff in New Window,
 * Sync with Deployed). They load once the window is up, to keep its start small.
 */
export function activateDiffEditing(): () => void {
  let dispose: (() => void) | undefined;
  let disposed = false;
  void import("./diffActions").then(({ registerDiffActions }) => {
    if (!disposed) dispose = registerDiffActions();
  });
  return () => {
    disposed = true;
    dispose?.();
  };
}
