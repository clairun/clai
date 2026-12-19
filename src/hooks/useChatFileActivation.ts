import { useCallback, useLayoutEffect, useRef } from 'react';
import {
  hasDirectorySyntax,
  hasParentReference,
  type FileActivation,
} from '../components/Chat/WorkspaceFileContext';
import { openWorkspaceArtifact } from '../workspace/client';

interface ChatFileActivationOptions {
  workspaceId: string;
  /**
   * Opens the file in the app's preview panel, at `line` when given. For a
   * backend answer, `answer.view` is what `currentView` returned when it was
   * asked and still returns: open only if the user's view is still that one
   * when the change applies, after any change already queued (a link in the
   * preview, say) that the view does not show yet.
   */
  openPreview: (path: string, line?: number, answer?: { view: unknown }) => void;
  /**
   * An activation of `path` that newer activations in its workspace followed
   * answered with a preview, and the user has not moved on since it was
   * asked. If `shown`, what `currentPreview` returned when it was asked, is
   * a preview of `path` still shown, reload it at `line` in place: a newer
   * link that opened in the default app, or has not answered yet, does not
   * supersede it.
   */
  refreshPreview?: (path: string, line: number | undefined, shown: unknown) => void;
  /** Shows a failure to the user. */
  onError: (message: string) => void;
  /**
   * The backend failed to open `path`, in the workspace visit it was asked
   * from, whether or not newer activations followed; `shown` is what
   * `currentPreview` returned when it was asked. Any preview of `path` shown
   * then is stale.
   */
  onOpenFailed?: (path: string, shown: unknown) => void;
  /**
   * The workspace view the user is looking at, compared by identity: it must
   * return a new value whenever they open another file, panel or task, and
   * keep it when the app refreshes or closes a preview on their behalf.
   */
  currentView: () => unknown;
  /**
   * The preview on screen, captured at each activation and handed back to
   * `refreshPreview` and `onOpenFailed`. Unlike `currentView`, it changes
   * when the app refreshes a preview in place, so the next activation names
   * the preview actually shown.
   */
  currentPreview?: () => unknown;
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
 * - So is a link that ends as a folder does (`plot.png/`, `plot.png/.`):
 *   resolution drops the ending and would reach the file `plot.png`.
 * - A leading `/` that resolution could not match to the workspace folder
 *   never reaches the OS. While the folder is unknown it is refused: an
 *   absolute path inside the workspace cannot be told apart yet. Outside the
 *   known folder it takes the preview route, whose header names the
 *   workspace file it resolved to: it may mean a host path (`/tmp/out.png`)
 *   whose workspace namesake the OS would otherwise open.
 * - Activating a file whose open is still pending sends nothing new, but its
 *   answer serves the newer activation. (The link itself ignores the later
 *   clicks of a double click.)
 * - A preview answer counts only in the workspace visit and view it was
 *   asked from: a slow answer never replaces where the user has gone since.
 *   The latest request in its workspace opens the preview; an older one may
 *   only refresh the preview of the same file through `refreshPreview`.
 * - A failed answer in the workspace visit it was asked from reaches
 *   `onOpenFailed`, even when newer activations followed: the preview it
 *   shows to be stale must not stay up silently.
 * - A failed answer is reported unless a newer activation in the same
 *   workspace has reported an error, including a refusal: it never replaces
 *   a newer error or brings back one the user dismissed. Activations in
 *   other workspaces, and newer ones that succeeded, do not hide it.
 */
export function useChatFileActivation({
  workspaceId,
  openPreview,
  onError,
  refreshPreview,
  onOpenFailed,
  currentView,
  currentPreview,
}: ChatFileActivationOptions) {
  // In-flight opens by workspace and path: the latest request for each, with
  // its line, the workspace visit and view it was made from, and the preview
  // shown then.
  const pending = useRef(
    new Map<string, { request: number; line?: number; visit: number; view: unknown; shown: unknown }>()
  );
  const requests = useRef(0);
  // By workspace: the newest request, and the newest one that reported an
  // error.
  const latest = useRef(new Map<string, number>());
  const lastError = useRef(new Map<string, number>());
  // Counts the workspaces the page has shown, so a switch away and back still
  // tells an answer that it is late.
  const visit = useRef(0);
  useLayoutEffect(() => {
    visit.current += 1;
  }, [workspaceId]);

  return useCallback(
    ({ path, line, href, absolute }: FileActivation) => {
      const request = ++requests.current;
      latest.current.set(workspaceId, request);
      const refuse = (message: string) => {
        lastError.current.set(workspaceId, request);
        onError(message);
      };
      if (hasParentReference(href)) {
        refuse(`Not opening ${href}: links from chat cannot use "..".`);
        return;
      }
      if (hasDirectorySyntax(href)) {
        refuse(`Not opening ${href}: links from chat must name a file, not a folder.`);
        return;
      }
      if (absolute === 'unresolved') {
        refuse(`Not opening ${href} yet: the workspace folder is still loading. Try again in a moment.`);
        return;
      }
      if (absolute === 'outside' || isMemoryPath(path)) {
        openPreview(path, line);
        return;
      }
      const key = `${workspaceId}\u0000${path}`;
      const inFlight = pending.current.has(key);
      pending.current.set(key, {
        request,
        line,
        visit: visit.current,
        view: currentView(),
        shown: currentPreview?.(),
      });
      if (inFlight) return;
      const fail = (message: string) => {
        const asked = pending.current.get(key);
        if (!asked) return;
        if (asked.visit === visit.current) onOpenFailed?.(path, asked.shown);
        if ((lastError.current.get(workspaceId) ?? 0) > asked.request) return;
        lastError.current.set(workspaceId, asked.request);
        onError(message);
      };
      openWorkspaceArtifact(workspaceId, path, 'chat')
        .then((result) => {
          if (result === 'opened') return;
          if (result !== 'preview') {
            fail(`Unexpected response while opening ${path}.`);
            return;
          }
          const asked = pending.current.get(key);
          if (!asked || asked.visit !== visit.current || !Object.is(currentView(), asked.view)) return;
          if (asked.request === latest.current.get(workspaceId)) {
            openPreview(path, asked.line, { view: asked.view });
          }
          else refreshPreview?.(path, asked.line, asked.shown);
        })
        .catch((err: unknown) => fail(errorText(err, path)))
        .finally(() => pending.current.delete(key));
    },
    [workspaceId, openPreview, onError, refreshPreview, onOpenFailed, currentView, currentPreview]
  );
}
