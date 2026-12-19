import { useCallback, useRef } from 'react';
import { openWorkspaceArtifact } from '../workspace/client';

interface ChatFileActivationOptions {
  workspaceId: string;
  /** Opens the file in the app's preview panel, at `line` when given. */
  openPreview: (path: string, line?: number) => void;
  /** Shows a failure to the user. */
  onError: (message: string) => void;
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
 * nothing falls back to another route. A second activation of a file whose
 * first is still pending is ignored, so a double click opens it once.
 */
export function useChatFileActivation({ workspaceId, openPreview, onError }: ChatFileActivationOptions) {
  const pending = useRef(new Set<string>());
  return useCallback(
    (path: string, line?: number) => {
      if (isMemoryPath(path)) {
        openPreview(path, line);
        return;
      }
      const key = `${workspaceId}\u0000${path}`;
      if (pending.current.has(key)) return;
      pending.current.add(key);
      openWorkspaceArtifact(workspaceId, path, 'chat')
        .then((result) => {
          if (result === 'preview') openPreview(path, line);
          else if (result !== 'opened') onError(`Unexpected response while opening ${path}.`);
        })
        .catch((err: unknown) => onError(errorText(err, path)))
        .finally(() => pending.current.delete(key));
    },
    [workspaceId, openPreview, onError]
  );
}
