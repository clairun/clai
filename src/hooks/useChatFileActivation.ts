import { useCallback, useLayoutEffect, useRef } from 'react';
import { hasParentReference, type FileActivation } from '../components/Chat/WorkspaceFileContext';
import { openWorkspaceArtifact } from '../workspace/client';

interface ChatFileActivationOptions {
  workspaceId: string;
  /** Opens the file in the app's preview panel, at `line` when given. */
  openPreview: (path: string, line?: number) => void;
  /** Shows a failure to the user. */
  onError: (message: string) => void;
  /**
   * The workspace view the user is looking at, compared by identity: it must
   * return a new value whenever they open another file, panel or task.
   */
  currentView: () => unknown;
}

// Memories are private app state the backend never opens externally; chat
// links to them keep the preview route.
const isMemoryPath = (path: string): boolean => path.startsWith('.clai/memory/');

const errorText = (err: unknown, path: string): string => {
  if (typeof err === 'string' && err) return err;
  if (err instanceof Error && err.message) return err.message;
  return `Failed to open ${path}.`;
};

/**
 * The handler for a deliberate click or keyboard activation of a workspace
 * file link in chat. The backend previews files the app can show (the panel
 * then opens at `line`) and hands every other file to the OS default app,
 * leaving the panel as it was. Refusals and launch failures reach `onError`;
 * nothing falls back to another route.
 *
 * - A link whose target climbs with `..` is refused before anything is asked:
 *   resolution would quietly turn `../plot.png` into the workspace's own
 *   `plot.png`.
 * - Activating a file whose open is still pending sends nothing new, but its
 *   answer serves the newer activation. (The link itself ignores the later
 *   clicks of a double click.)
 * - A preview answer is applied only for the latest request, in the
 *   workspace and view it was asked from: a slow answer never replaces where
 *   the user has gone since.
 */
export function useChatFileActivation({
  workspaceId,
  openPreview,
  onError,
  currentView,
}: ChatFileActivationOptions) {
  // In-flight opens by workspace and path: the latest request for each, with
  // its line and the workspace visit and view it was made from.
  const pending = useRef(
    new Map<string, { request: number; line?: number; visit: number; view: unknown }>()
  );
  const latest = useRef(0);
  // Counts the workspaces the page has shown, so a switch away and back still
  // tells an answer that it is late.
  const visit = useRef(0);
  useLayoutEffect(() => {
    visit.current += 1;
  }, [workspaceId]);

  return useCallback(
    ({ path, line, href }: FileActivation) => {
      const request = ++latest.current;
      if (hasParentReference(href)) {
        onError(`Not opening ${href}: links from chat cannot use "..".`);
        return;
      }
      if (isMemoryPath(path)) {
        openPreview(path, line);
        return;
      }
      const key = `${workspaceId}\u0000${path}`;
      const inFlight = pending.current.has(key);
      pending.current.set(key, { request, line, visit: visit.current, view: currentView() });
      if (inFlight) return;
      openWorkspaceArtifact(workspaceId, path, 'chat')
        .then((result) => {
          if (result === 'opened') return;
          if (result !== 'preview') {
            onError(`Unexpected response while opening ${path}.`);
            return;
          }
          const asked = pending.current.get(key);
          if (
            asked?.request === latest.current &&
            asked.visit === visit.current &&
            Object.is(currentView(), asked.view)
          ) {
            openPreview(path, asked.line);
          }
        })
        .catch((err: unknown) => onError(errorText(err, path)))
        .finally(() => pending.current.delete(key));
    },
    [workspaceId, openPreview, onError, currentView]
  );
}
