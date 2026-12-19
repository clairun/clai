import { createContext, useContext, useMemo } from 'react';
import { resolveWorkspacePath } from '../../utils/htmlBundle';

/** A file link the user activated: where it resolves and the target as written. */
export interface FileActivation {
  path: string;
  line?: number;
  href: string;
}

export type ActivateFile = (link: FileActivation) => void;

/**
 * Where a piece of markdown "lives" in the workspace, so embedded content
 * that references sibling files by relative path (a `.vl.json` chart spec,
 * the CSV a spec points at through `data.url`, an image, a link to another
 * file) can be resolved and read through the workspace file API.
 *
 * - `workspaceId`: the workspace whose files relative paths resolve into.
 * - `basePath`: workspace-relative path of the document being rendered; the
 *   directory part is the base for relative references. Empty string means
 *   the workspace root (chat messages have no file of their own).
 * - `rootPath`: absolute filesystem path of the workspace, when known, so a
 *   reference written as an absolute path inside it resolves too.
 * - `openFile`: opens a workspace file in the app's preview panel. Without
 *   it, links to workspace files don't navigate.
 * - `activateFile`: replaces `openFile` for a link the user deliberately
 *   clicks or activates by keyboard; it may hand the file to the OS default
 *   app instead of previewing it. Only the workspace chat sets it, and
 *   `useDocumentLocation` never inherits it, so documents nested inside
 *   (previews, task logs) keep the plain preview route. It also gets the
 *   link target as written, so it can refuse what resolution would hide.
 *
 * `null` (no provider) means relative references cannot be resolved; the
 * consumer should degrade to an explanatory placeholder, not throw.
 */
export interface WorkspaceFileLocation {
  workspaceId: string;
  basePath: string;
  rootPath?: string;
  openFile?: (path: string, line?: number) => void;
  activateFile?: ActivateFile;
}

export const WorkspaceFileContext = createContext<WorkspaceFileLocation | null>(null);

export const useWorkspaceFileLocation = (): WorkspaceFileLocation | null =>
  useContext(WorkspaceFileContext);

/**
 * The location of a document in `workspaceId`, keeping the enclosing
 * provider's workspace-wide `rootPath` and `openFile` when it is for the same
 * workspace. `openFile` overrides the inherited opener. `activateFile` is
 * never inherited: only the caller that passes it gets it.
 */
export const useDocumentLocation = (
  workspaceId: string,
  basePath: string,
  openFile?: (path: string, line?: number) => void,
  activateFile?: ActivateFile,
): WorkspaceFileLocation => {
  const parent = useWorkspaceFileLocation();
  const inherited = parent?.workspaceId === workspaceId ? parent : null;
  const rootPath = inherited?.rootPath;
  const opener = openFile ?? inherited?.openFile;
  return useMemo(
    () => ({ workspaceId, basePath, rootPath, openFile: opener, activateFile }),
    [workspaceId, basePath, rootPath, opener, activateFile],
  );
};

const decodePath = (href: string): string => {
  try {
    return decodeURI(href);
  } catch {
    return href; // a stray `%` that is part of the file name
  }
};

/**
 * Resolve a workspace reference from markdown (an image `src` or link `href`
 * without a URL scheme, see `isWorkspaceRelativeHref`) to a workspace-relative
 * path:
 * - relative: against the document (chat: the workspace root);
 * - leading `/`: the workspace root;
 * - an absolute filesystem path inside `rootPath`: that file.
 * Markdown percent-encodes targets, so they are decoded; `?query`/`#fragment`
 * are dropped. Returns '' for the workspace root itself.
 */
export const resolveWorkspaceHref = (
  location: Pick<WorkspaceFileLocation, 'basePath' | 'rootPath'> | null,
  href: string,
): string => {
  const target = decodePath(href.trim().replace(/[?#].*$/, ''));
  const root = location?.rootPath?.replace(/\/+$/, '');
  if (root && (target === root || target.startsWith(`${root}/`))) {
    return resolveWorkspacePath('', target.slice(root.length));
  }
  return resolveWorkspacePath(location?.basePath ?? '', target);
};

/**
 * Whether a file link target, as written, names a `..` component once
 * decoded: `../plot.png`, `%2E%2E/plot.png`, `..%2Fplot.png`, `..\plot.png`.
 * Resolution collapses such components and drops those above the root, so a
 * target that climbs out of the workspace would otherwise reach a same-named
 * file inside it. Both URI decodings are checked, so an encoded separator
 * cannot hide one.
 */
export const hasParentReference = (href: string): boolean => {
  const target = href.trim().replace(/[?#].*$/, '').replace(/:[1-9]\d*$/, '');
  const decodings = [target, decodePath(target)];
  try {
    decodings.push(decodeURIComponent(target));
  } catch {
    // not decodable as a whole; the other forms still apply
  }
  return decodings.some((form) => form.split(/[\\/]/).includes('..'));
};

/** A literal trailing `:line` is link metadata; `%3A` keeps a filename colon. */
export const resolveWorkspaceFileLink = (
  location: Pick<WorkspaceFileLocation, 'basePath' | 'rootPath'> | null,
  href: string,
): { path: string; line?: number } => {
  const target = href.trim().replace(/[?#].*$/, '');
  const match = /^(.*):([1-9]\d*)$/.exec(target);
  const line = match ? Number(match[2]) : undefined;
  // decodeURI preserves encoded reserved characters, including a filename colon.
  if (match?.[1] && Number.isSafeInteger(line)) {
    return { path: resolveWorkspaceHref(location, match[1].replace(/%3a/gi, ':')), line };
  }
  return { path: resolveWorkspaceHref(location, href.replace(/%3a/gi, ':')) };
};
