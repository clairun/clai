import { createContext, useContext, useMemo } from 'react';
import { joinWorkspacePath, resolveWorkspacePath } from '../../utils/htmlBundle';

/**
 * How a target with a leading `/` resolved, when it did not name a file
 * inside the known workspace folder:
 * - `outside`: the folder is known and the target is not in it, so it was
 *   read as workspace-root syntax (`/reports/q3.pdf`). It may instead have
 *   meant a host path such as `/tmp/out.png`, which then names a different
 *   file of the same name in the workspace.
 * - `unresolved`: the folder is not known yet, so an absolute path inside it
 *   could not be told apart and resolved as workspace-root syntax too.
 */
export type AbsoluteTarget = 'outside' | 'unresolved';

/**
 * A file link the user activated: where it resolves, the target as written
 * and, for a leading `/` not matched to the workspace folder, why.
 */
export interface FileActivation {
  path: string;
  line?: number;
  href: string;
  absolute?: AbsoluteTarget;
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

// Chat activation decodes exactly instead (see `resolveActivatedFileLink`):
// every valid escape, a run at a time so a multi-byte character decodes
// whole, reserved characters included (`%23` is a `#` in the name, `%2F` a
// separator), so `a%23b.png` and `a%2523b.png` name different files. A stray
// `%`, or a run that is not UTF-8, stays as written.
const decodeExact = (href: string): string =>
  href.replace(/(?:%[0-9a-f]{2})+/gi, (run) => {
    try {
      return decodeURIComponent(run);
    } catch {
      return run;
    }
  });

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
): string => resolveDecoded(location, decodePath(href.trim().replace(/[?#].*$/, ''))).path;

const resolveDecoded = (
  location: Pick<WorkspaceFileLocation, 'basePath' | 'rootPath'> | null,
  target: string,
): { path: string; absolute?: AbsoluteTarget } => {
  // The root is matched before resolveWorkspacePath trims, as it always was:
  // with root `/work`, `%20/work/a.png` resolves to `work/a.png`.
  const root = location?.rootPath?.replace(/\/+$/, '');
  if (root && (target === root || target.startsWith(`${root}/`))) {
    return { path: resolveWorkspacePath('', target.slice(root.length)) };
  }
  const path = resolveWorkspacePath(location?.basePath ?? '', target);
  if (!target.startsWith('/')) return { path };
  return { path, absolute: root ? 'outside' : 'unresolved' };
};

// As `resolveDecoded`, but the target is the file name exactly: no trimming,
// and `?`/`#` in it are part of the name.
const resolveExact = (
  location: Pick<WorkspaceFileLocation, 'basePath' | 'rootPath'> | null,
  target: string,
): { path: string; absolute?: AbsoluteTarget } => {
  if (!target) return { path: '' };
  const root = location?.rootPath?.replace(/\/+$/, '');
  if (root && (target === root || target.startsWith(`${root}/`))) {
    return { path: joinWorkspacePath('', target.slice(root.length)) };
  }
  const path = joinWorkspacePath(location?.basePath ?? '', target);
  if (!target.startsWith('/')) return { path };
  return { path, absolute: root ? 'outside' : 'unresolved' };
};

/**
 * A file link target split into its line and the target resolution reads:
 * `?query`/`#fragment` dropped, a literal trailing `:line` taken as link
 * metadata (`%3A` keeps a filename colon), then decoded. `written` is that
 * target before decoding; `exact` its decoding for chat activation.
 */
const splitFileLink = (
  href: string,
): { written: string; target: string; exact: string; line?: number } => {
  const link = href.trim().replace(/[?#].*$/, '');
  const match = /^(.*):([1-9]\d*)$/.exec(link);
  const line = match ? Number(match[2]) : undefined;
  const written = match?.[1] && Number.isSafeInteger(line) ? match[1] : link;
  // decodeURI preserves encoded reserved characters, including a filename colon.
  const target = decodePath(written.replace(/%3a/gi, ':'));
  const exact = decodeExact(written);
  return written === link ? { written, target, exact } : { written, target, exact, line };
};

/**
 * Whether a link target is a bare file name with an extension and a line,
 * `plot.png:2` or `main.rs:42`. URL syntax reads the name as a scheme, so
 * markdown sanitizing drops it; only chat activation keeps it (see
 * `MarkdownBlock`). No real scheme matches: the part before the colon must
 * contain a dot and the rest is only a line number.
 */
export const isBareFileLineHref = (href: string): boolean =>
  /^[^/\\?#:\s]*\.[^/\\?#:\s.]+:[1-9]\d*$/.test(href);

/**
 * Whether a file link target ends as a folder does: with a separator or a
 * `.` component (`plot.png/`, `plot.png/.`, `plot.png%2F`, `plot.png/%2E:3`).
 * Resolution drops both, so it would reach the file `plot.png` instead.
 * Checked on the forms `hasParentReference` checks, with the last component
 * trimmed, and either slash counting as a separator.
 */
export const hasDirectorySyntax = (href: string): boolean => {
  const { written, target, exact } = splitFileLink(href);
  const forms = [target, exact, written];
  try {
    forms.push(decodeURIComponent(written));
  } catch {
    // not decodable as a whole; the other forms still apply
  }
  return forms.some((form) => {
    const last = form.split(/[\\/]/).pop()?.trim();
    return last === '' || last === '.';
  });
};

/**
 * Whether a file link target names a `..` component. Resolution collapses
 * them, dropping those above the root, so a target that climbs out of the
 * workspace would otherwise reach a same-named file inside it. Checked:
 * - the components either resolution collapses: the decoded target, trimmed,
 *   so `%20../plot.png` and `plots/..%20:3` count, and its exact decoding;
 * - the target as written and fully decoded, split on either slash, so an
 *   encoded or backslash separator cannot hide one: `%2E%2E/plot.png`,
 *   `..%2Fplot.png`, `..\plot.png`.
 * A component counts once trimmed, so `.. ` and `%09..` do too.
 */
export const hasParentReference = (href: string): boolean => {
  const { written, target, exact } = splitFileLink(href);
  // resolveWorkspacePath trims the decoded target, then splits it on `/`.
  const forms = [target.trim(), exact, written, decodePath(written)];
  try {
    forms.push(decodeURIComponent(written));
  } catch {
    // not decodable as a whole; the other forms still apply
  }
  return forms.some((form) => form.split(/[\\/]/).some((part) => part.trim() === '..'));
};

/**
 * A file link's workspace path, from a literal trailing `:line` its line, and
 * for a leading `/` not matched to the workspace folder, why (see
 * `AbsoluteTarget`).
 */
export const resolveWorkspaceFileLink = (
  location: Pick<WorkspaceFileLocation, 'basePath' | 'rootPath'> | null,
  href: string,
): { path: string; line?: number; absolute?: AbsoluteTarget } => {
  const { target, line } = splitFileLink(href);
  const resolved = resolveDecoded(location, target);
  return line === undefined ? resolved : { ...resolved, line };
};

/**
 * As `resolveWorkspaceFileLink`, for a link the user activates in chat, where
 * the file may go to the OS: the target is decoded exactly (see
 * `decodeExact`) and keeps encoded whitespace at either end, so
 * `%20plot.png`, `plot.png%20` and `plot.png` each name their own file.
 * Every other route (previews, task logs, images, charts) keeps the
 * `decodeURI` reading.
 */
export const resolveActivatedFileLink = (
  location: Pick<WorkspaceFileLocation, 'basePath' | 'rootPath'> | null,
  href: string,
): { path: string; line?: number; absolute?: AbsoluteTarget } => {
  const { exact, line } = splitFileLink(href);
  const resolved = resolveExact(location, exact);
  return line === undefined ? resolved : { ...resolved, line };
};
