import { useCallback, useRef, useState } from 'react';
import { openWorkspaceArtifact } from '../workspace/client';

/** A manual "Open in default app" request: in flight, or its last failure. */
export type DefaultAppOpen = { status: 'opening' } | { status: 'failed'; message: string };

const keyOf = (workspaceId: string, path: string) => `${workspaceId}\u0000${path}`;

const failureMessage = (err: unknown): string =>
  typeof err === 'string' && err
    ? err
    : err instanceof Error && err.message
      ? err.message
      : 'Failed to open in the default app.';

/**
 * Manual "Open in default app" requests, by workspace and path. The page owns
 * them, so closing the preview or switching workspace neither forgets a
 * request in flight nor drops its failure: both show again when that file is
 * previewed. A request for a file that already has one in flight is ignored.
 * Success clears the entry; a new request replaces a failure.
 */
export function useDefaultAppOpens() {
  const [opens, setOpens] = useState<ReadonlyMap<string, DefaultAppOpen>>(() => new Map());
  // Read synchronously, so a second request before the re-render that
  // disables the button is still one launch.
  const inFlight = useRef(new Set<string>());

  const statusOf = useCallback(
    (workspaceId: string, path: string) => opens.get(keyOf(workspaceId, path)),
    [opens],
  );

  const open = useCallback(async (workspaceId: string, path: string) => {
    const key = keyOf(workspaceId, path);
    if (inFlight.current.has(key)) return;
    inFlight.current.add(key);
    const settle = (next?: DefaultAppOpen) =>
      setOpens((current) => {
        const updated = new Map(current);
        if (next) updated.set(key, next);
        else updated.delete(key);
        return updated;
      });
    settle({ status: 'opening' });
    try {
      await openWorkspaceArtifact(workspaceId, path, 'manual');
      settle();
    } catch (err) {
      settle({ status: 'failed', message: failureMessage(err) });
    } finally {
      inFlight.current.delete(key);
    }
  }, []);

  return { statusOf, open };
}
