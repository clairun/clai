/**
 * HTML preview bundler
 *
 * The artifact preview renders HTML into a unique-origin `srcDoc` iframe
 * (sandboxed, no `allow-same-origin`). A `srcDoc` document has base URL
 * `about:srcdoc`, so any *relative* reference a report makes — an external
 * stylesheet, a script, an image, a font behind a CSS `url(...)` — resolves
 * to nothing and the report renders unstyled.
 *
 * Rather than fight the sandbox with a `<base href>` + custom protocol
 * (fragile on WebKitGTK/Flatpak), this module turns a multi-file report into
 * a single self-contained HTML string: it walks the parsed document, pulls
 * every local sibling through `readWorkspaceFileBase64`, and inlines it
 * (CSS as text; scripts, images, fonts and media as `data:` URIs). Local
 * `preload="none"` media waits until the viewer asks for it, a size budget
 * bounds the whole document, and element and reference budgets bound the
 * work; a page past either gets no preview. The result drops straight into
 * the existing `srcDoc` with the security model unchanged.
 *
 * Absolute and remote references (`http(s):`, protocol-relative `//`,
 * `data:`, `blob:`, root-absolute `/…`, in-page `#…`) are left untouched.
 * A local reference that fails to load or passes a limit is taken out of
 * the page: left as written it would resolve against the app's own address.
 * One missing asset never breaks the rest of the preview, and the result
 * lists what was left out so the viewer can say so.
 */

import type { WorkspaceFileBytes } from '../generated/bindings';
import { readWorkspaceFileBase64 } from '../workspace/client';

// ── Path helpers ───────────────────────────────────────────────────────────

const dirname = (path: string): string => {
  const slash = path.lastIndexOf('/');
  return slash === -1 ? '' : path.slice(0, slash);
};

/**
 * Join a relative reference onto a base directory and collapse `.`/`..`
 * segments, yielding a clean workspace-relative path. The Rust side
 * re-normalizes and rejects anything escaping the workspace root, so this is
 * about producing a sensible lookup key, not a security boundary.
 */
const joinPath = (baseDir: string, rel: string): string => {
  const parts = (baseDir ? baseDir.split('/') : []).concat(rel.split('/'));
  const out: string[] = [];
  for (const part of parts) {
    if (part === '' || part === '.') continue;
    if (part === '..') {
      out.pop();
      continue;
    }
    out.push(part);
  }
  return out.join('/');
};

/** `text` as the URL parser reads it: outer controls and spaces dropped, tabs and newlines removed. */
const urlText = (text: string): string => {
  let start = 0;
  let end = text.length;
  while (start < end && text.charCodeAt(start) <= 0x20) start += 1;
  while (end > start && text.charCodeAt(end - 1) <= 0x20) end -= 1;
  return text.slice(start, end).replace(/[\t\n\r]/g, '');
};

/** Strip a `?query` / `#fragment` suffix used for cache-busting fonts etc. */
const stripQuery = (url: string): string => {
  const cut = url.search(/[?#]/);
  return cut === -1 ? url : url.slice(0, cut);
};

/**
 * Whether a URL points at a local sibling we can inline. Rejects empty
 * values, in-page anchors, root-absolute paths (`/…`, or `\…`, which the
 * URL parser reads the same way), and anything carrying a URL scheme
 * (`http:`, `https:`, `data:`, `blob:`, `mailto:`, protocol-relative
 * `//…`, …).
 */
const isInlinableUrl = (url: string | null | undefined): url is string => {
  if (!url) return false;
  const u = urlText(url);
  if (u === '' || u.startsWith('#') || u.startsWith('/') || u.startsWith('\\')) return false;
  // Any leading `scheme:` (or protocol-relative `//`, caught above) is remote.
  if (/^[a-z][a-z0-9+.-]*:/i.test(u)) return false;
  return true;
};

// Local references resolve as URLs, as they would were the workspace
// served from the root of this stand-in origin, so every spelling of one
// URL names one file.
const WORKSPACE_ORIGIN = 'https://workspace.invalid';

/** The URL of workspace directory `dir`, each name escaped to read back as written; null if one can't be. */
const directoryUrl = (dir: string): string | null => {
  try {
    return `${WORKSPACE_ORIGIN}/${dir.split('/').filter(Boolean).map((name) => `${encodeURIComponent(name)}/`).join('')}`;
  } catch {
    return null;
  }
};

/** A local reference: the URL the browser would give it, and the workspace file that URL names. */
interface LocalTarget {
  url: URL;
  path: string;
}

/**
 * Resolve local reference `ref`, which appears in workspace directory
 * `dir`, as a URL against that directory, then decode each path name once
 * as UTF-8: `my%20clip.mp4` and ` my clip.mp4 ` both name `my clip.mp4`,
 * and `my%2520clip.mp4` names `my%20clip.mp4`. The query and fragment
 * name no file, and `..` stops at the workspace root. A decoded name is
 * never read as a URL again. Null for a reference no file can answer: a
 * malformed escape, invalid UTF-8, an escaped NUL, `/` or `\`, or a URL
 * that leaves the workspace.
 */
const resolveLocal = (dir: string, ref: string): LocalTarget | null => {
  const base = directoryUrl(dir);
  if (base === null) return null;
  let url: URL;
  try {
    url = new URL(ref, base);
  } catch {
    return null;
  }
  if (url.origin !== WORKSPACE_ORIGIN || url.username !== '' || url.password !== '') return null;
  const names: string[] = [];
  // Empty names are skipped: the backend's path lookup collapses repeated
  // separators.
  for (const segment of url.pathname.split('/')) {
    if (segment === '') continue;
    let name: string;
    try {
      name = decodeURIComponent(segment);
    } catch {
      return null;
    }
    if (name === '.' || name === '..' || /[\0/\\]/.test(name)) return null;
    names.push(name);
  }
  return names.length === 0 ? null : { url, path: names.join('/') };
};

/**
 * Whether a link href points at another file in the workspace (a relative or
 * root-absolute path) rather than somewhere external. External = empty, an
 * in-page `#anchor`, protocol-relative `//host`, or any explicit URL scheme
 * (`https:`, `mailto:`, …). Used to decide whether a click in a preview
 * should navigate to a sibling artifact or open in the OS browser.
 */
export function isWorkspaceRelativeHref(href: string | null | undefined): boolean {
  const h = (href ?? '').trim();
  if (!h || h.startsWith('#') || h.startsWith('//')) return false;
  if (/^[a-z][a-z0-9+.-]*:/i.test(h)) return false; // has a scheme → external
  return true;
}

/**
 * Resolve a relative href that appears *inside* the artifact `baseFilePath`
 * into a clean workspace-relative path, dropping any `?query`/`#fragment`.
 * Used to turn an in-document link (`<a href="2026-05-31.html">`) into the
 * sibling artifact's workspace path so the preview can navigate to it.
 * A leading `/` is treated as workspace-root-relative.
 */
export function resolveWorkspacePath(baseFilePath: string, href: string): string {
  const cleaned = stripQuery((href ?? '').trim());
  if (!cleaned) return '';
  const baseDir = cleaned.startsWith('/') ? '' : dirname(baseFilePath);
  return joinPath(baseDir, cleaned);
}

// ── Limits ───────────────────────────────────────────────────────────────────

/**
 * Most characters of local content embedded into one preview, counted at
 * each place it lands (a file referenced three times counts three times).
 * Room for two of the largest assets the backend serves (10 MB, ~13.3 MB as
 * base64) plus the rest of a page. The same number bounds the file content
 * a build holds in memory (base64 plus decoded text, once per file); reads
 * already in flight when it runs out may add up to MAX_CONCURRENT_READS
 * more files until they're dropped.
 */
export const MAX_EMBEDDED_CHARS = 32 * 1024 * 1024;
/** Most distinct local files one preview reads. */
export const MAX_LOCAL_FILES = 256;
/** Reads in flight at once, so a page with many assets can't pile them up. */
export const MAX_CONCURRENT_READS = 4;
/**
 * Most references one preview examines, local or not: each visit an
 * element pass below will make, counted in the page as written before
 * anything changes or is read, then every url(), @import and srcset
 * candidate as it's met (a stylesheet imported twice is examined twice).
 * A page past this isn't previewed; its source is shown instead.
 */
export const MAX_REFERENCES = 50_000;
/**
 * Most elements one preview handles, checked twice: in the text as written,
 * counting each `<` followed by an ASCII letter, before it's parsed, then
 * in the parsed page, counting elements the parser added (`<html>`,
 * `<tbody>`, …). Parsing and rendering a page this dense can already take
 * hundreds of MB in the webview. A page past either count isn't
 * previewed; its source is shown instead.
 */
export const MAX_ELEMENTS = 100_000;
/**
 * Most characters of attribute names and values in the parsed page,
 * template contents included, counted before anything changes. The parser
 * copies a formatting element with its attributes into each later
 * paragraph it reopens in, so a short page can hold, and serialize to,
 * many times its own length. A page past this isn't previewed; its source
 * is shown instead. Parsing itself happens before this check.
 */
export const MAX_ATTRIBUTE_CHARS = 32 * 1024 * 1024;
/**
 * Reference operations pending at once across the whole build: one per
 * embedded reference, plus a stylesheet being read. Nested stylesheets
 * share these; the next operation starts when one settles.
 */
const MAX_PENDING_REFERENCES = 64;

// ── Bundle context ───────────────────────────────────────────────────────────

/** A reference left out because embedding it would pass a limit. */
class OverLimit extends Error {}

/** The page has more references than MAX_REFERENCES; ends the build. */
class TooManyReferences extends Error {}

/** The page has more elements than MAX_ELEMENTS; ends the build. */
class TooManyElements extends Error {}

/** The page has more attribute characters than MAX_ATTRIBUTE_CHARS; ends the build. */
class TooMuchAttributeText extends Error {}

/** The page has a declarative shadow root template; ends the build. */
class DeclarativeShadowRoot extends Error {}

/** A local reference that names no workspace file; recorded as failed. */
class UnusableReference extends Error {}

const abortError = (): Error => new DOMException('The preview build was cancelled.', 'AbortError');

const throwIfAborted = (signal: AbortSignal | undefined): void => {
  if (signal?.aborted) throw abortError();
};

interface Slots {
  acquire: () => Promise<void>;
  release: () => void;
}

/** `limit` slots, handed to waiters in the order they asked. */
const createSlots = (limit: number): Slots => {
  let free = limit;
  const waiting: (() => void)[] = [];
  return {
    acquire: () => {
      if (free > 0) {
        free -= 1;
        return Promise.resolve();
      }
      return new Promise<void>((resolve) => waiting.push(resolve));
    },
    release: () => {
      const next = waiting.shift();
      if (next) next();
      else free += 1;
    },
  };
};

/** Decode a base64 payload from `readWorkspaceFileBase64` as UTF-8 text. */
export const base64ToText = (base64: string): string => {
  const binary = atob(base64);
  const bytes = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i += 1) bytes[i] = binary.charCodeAt(i);
  return new TextDecoder('utf-8').decode(bytes);
};

interface BundleContext {
  /**
   * Bytes of a local file: one read per path, at most MAX_CONCURRENT_READS
   * at once, none started once a limit is reached. A file that failed or
   * didn't fit stays rejected, so later references neither re-read nor
   * re-decode it.
   */
  read: (path: string) => Promise<WorkspaceFileBytes>;
  /** Text of a local file, decoded once and charged at each use. */
  readText: (path: string) => Promise<string>;
  /** A `data:` URI for a local file, charged at each use. */
  readDataUri: (path: string) => Promise<string>;
  /** `prefix + base64`, charged before it's built, or throw OverLimit. */
  embed: (prefix: string, base64: string) => string;
  /** `text` already built, charged again for one more use, or throw OverLimit. */
  charge: (text: string) => string;
  /**
   * The file local reference `ref` in directory `dir` names, or record the
   * reference as failed, as written, and throw UnusableReference.
   */
  local: (dir: string, ref: string) => LocalTarget;
  /** Count `count` examined references, or throw TooManyReferences. */
  examine: (count?: number) => void;
  /** The MAX_PENDING_REFERENCES slots every reference operation holds. */
  pending: Slots;
  /**
   * Called by every site that leaves a reference out after a failure.
   * Rethrows when the build was cancelled or has too many references, and
   * counts limit hits; read failures were recorded where they happened.
   */
  skip: (error: unknown) => void;
  failedPaths: () => string[];
  omittedCount: () => number;
}

const createContext = (workspaceId: string, signal: AbortSignal | undefined): BundleContext => {
  const files = new Map<string, Promise<WorkspaceFileBytes>>();
  const texts = new Map<string, Promise<string>>();
  const failed = new Set<string>();
  let omitted = 0;
  let embedded = 0;
  let retained = 0;
  let examined = 0;
  // Set when any budget runs out: reads that haven't started never do.
  let exhausted = false;
  const reading = createSlots(MAX_CONCURRENT_READS);

  /** Count `chars` against a budget, or mark the build exhausted and throw. */
  const spend = (used: number, chars: number): number => {
    if (used + chars > MAX_EMBEDDED_CHARS) {
      exhausted = true;
      throw new OverLimit();
    }
    return used + chars;
  };

  // A path refused before any read is remembered nowhere, so neither cache
  // outgrows MAX_LOCAL_FILES.
  const refuses = (path: string): boolean => !files.has(path) && (exhausted || files.size >= MAX_LOCAL_FILES);

  const read = (path: string): Promise<WorkspaceFileBytes> => {
    const cached = files.get(path);
    if (cached) return cached;
    if (refuses(path)) return Promise.reject(new OverLimit());
    const pending = (async () => {
      await reading.acquire();
      try {
        // Checked after the wait so queued reads never start once cancelled
        // or out of budget.
        throwIfAborted(signal);
        if (exhausted) throw new OverLimit();
        let file: WorkspaceFileBytes;
        try {
          file = await readWorkspaceFileBase64(workspaceId, path);
        } catch (error) {
          if (!signal?.aborted) failed.add(path);
          throw error;
        }
        throwIfAborted(signal);
        // Only a payload that fits is kept; anything else, including reads
        // that were in flight when a limit was reached, is dropped here.
        if (exhausted) throw new OverLimit();
        retained = spend(retained, file.base64.length);
        return file;
      } finally {
        reading.release();
      }
    })();
    files.set(path, pending);
    return pending;
  };

  const textOf = (path: string): Promise<string> => {
    let text = texts.get(path);
    if (!text) {
      if (refuses(path)) return Promise.reject(new OverLimit());
      text = read(path).then(({ base64 }) => {
        const decoded = base64ToText(base64);
        retained = spend(retained, decoded.length);
        return decoded;
      });
      texts.set(path, text);
    }
    return text;
  };

  const embed = (prefix: string, base64: string): string => {
    embedded = spend(embedded, prefix.length + base64.length);
    return prefix + base64;
  };

  return {
    read,
    readText: async (path) => {
      const text = await textOf(path);
      embedded = spend(embedded, text.length);
      return text;
    },
    readDataUri: async (path) => {
      const { mime, base64 } = await read(path);
      return embed(`data:${mime};base64,`, base64);
    },
    embed,
    charge: (text) => {
      embedded = spend(embedded, text.length);
      return text;
    },
    local: (dir, ref) => {
      const target = resolveLocal(dir, ref);
      if (target) return target;
      failed.add(joinPath(dir, stripQuery(urlText(ref))));
      throw new UnusableReference();
    },
    examine: (count = 1) => {
      examined += count;
      if (examined > MAX_REFERENCES) {
        exhausted = true;
        throw new TooManyReferences();
      }
    },
    pending: createSlots(MAX_PENDING_REFERENCES),
    skip: (error) => {
      throwIfAborted(signal);
      if (error instanceof TooManyReferences) throw error;
      if (error instanceof OverLimit) omitted += 1;
    },
    failedPaths: () => [...failed],
    omittedCount: () => omitted,
  };
};

// ── Reference operations ─────────────────────────────────────────────────────

/** `items` one at a time, each examined against the reference budget first. */
function* examineEach<T>(ctx: BundleContext, items: Iterable<T>): Generator<T> {
  for (const item of items) {
    ctx.examine();
    yield item;
  }
}

interface Operations {
  /**
   * Wait for a free slot, then start `operation`, which holds the slot
   * until it settles. An operation never waits for a slot itself, so
   * stylesheets (which hold slots only while being read) are walked by
   * their caller, one at a time.
   */
  start: (operation: () => Promise<void>) => Promise<void>;
  /** Wait for every operation started here; rethrows the first failure. */
  settle: () => Promise<void>;
}

/**
 * A group of reference operations under the build's shared
 * MAX_PENDING_REFERENCES slots. Operations handle their own expected
 * failures; one that throws (a cancel, too many references) ends the
 * group: nothing more starts and `settle` rethrows it.
 */
const operations = (ctx: BundleContext): Operations => {
  const running = new Set<Promise<void>>();
  // Only the first is rethrown; later ones come from the same ending.
  const failures: unknown[] = [];
  return {
    start: async (operation) => {
      if (failures.length > 0) throw failures[0];
      await ctx.pending.acquire();
      if (failures.length > 0) {
        ctx.pending.release();
        throw failures[0];
      }
      // Rejections are kept, not left unobserved, if the build ends first.
      const settled: Promise<void> = Promise.resolve()
        .then(operation)
        .catch((error: unknown) => {
          failures.push(error);
        })
        .finally(() => {
          ctx.pending.release();
          running.delete(settled);
        });
      running.add(settled);
    },
    settle: async () => {
      await Promise.all(running);
      if (failures.length > 0) throw failures[0];
    },
  };
};

// ── CSS inlining (handles @import and url(), recursively) ────────────────────

// CSS whitespace is these five characters only: a no-break space, say, is
// part of a bare URL, as it is of a file name.
const CSS_SPACE = String.raw`[ \t\n\r\f]`;
// `url(x)`, `url('x')` or `url("x")`. A bare URL holds no space, quote or
// parenthesis, so no two repetitions here can match the same characters.
const CSS_URL = String.raw`url\(${CSS_SPACE}*(?:"([^"]*)"|'([^']*)'|([^ \t\n\r\f"'()]+))${CSS_SPACE}*\)`;
// `@import "x";`, `@import url(x) screen;` or a `url(x)` anywhere else, in
// one forward scan: inlined text is never scanned again by the file that
// imports it. An attempt that fails stops at the next quote, parenthesis,
// space, `;`, `{` or `@`, so malformed CSS is scanned in linear time.
const CSS_REFERENCE_RE = new RegExp(String.raw`@import${CSS_SPACE}+(?:${CSS_URL}|"([^"]*)"|'([^']*)')[^;{@]*;|${CSS_URL}`, 'gi');

const MAX_CSS_DEPTH = 8;

// A local reference left in the page would resolve against the app's own
// address (a `srcDoc` frame's base URL is its parent's), never the
// workspace, so whatever isn't embedded is taken out instead: CSS gets an
// empty `data:` URL, elements lose the attribute.
const EMPTY_CSS_URL = 'url("data:,")';

/** A stylesheet file with its @imports and url()s inlined. */
const stylesheetCss = async (ctx: BundleContext, path: string, depth: number): Promise<string> => {
  let text = '';
  await ctx.pending.acquire();
  try {
    text = await ctx.readText(path);
  } finally {
    ctx.pending.release();
  }
  // The file's url()s resolve against its own directory.
  return inlineCss(ctx, text, dirname(path), depth);
};

/**
 * CSS with its @imports inlined in place and its url()s as data URIs.
 * Each @import is inlined before the scan goes on, so a nested fan-out
 * never has more than MAX_PENDING_REFERENCES url()s pending.
 */
const inlineCss = async (
  ctx: BundleContext,
  cssText: string,
  cssDir: string,
  depth: number,
): Promise<string> => {
  const edits: { index: number; length: number; text: string }[] = [];
  const urls = operations(ctx);
  for (const match of examineEach(ctx, cssText.matchAll(CSS_REFERENCE_RE))) {
    // Only the groups of the form that matched are set.
    const url = match.slice(1).find(Boolean);
    if (!isInlinableUrl(url)) continue;
    // Edits are made in match order, so they stay sorted.
    const edit = { index: match.index, length: match[0].length, text: '' };
    edits.push(edit);
    if (match[0].startsWith('@')) {
      try {
        if (depth >= MAX_CSS_DEPTH) throw new OverLimit();
        edit.text = await stylesheetCss(ctx, ctx.local(cssDir, url).path, depth + 1);
      } catch (error) {
        ctx.skip(error);
      }
      continue;
    }
    await urls.start(async () => {
      try {
        edit.text = `url("${await ctx.readDataUri(ctx.local(cssDir, url).path)}")`;
      } catch (error) {
        ctx.skip(error);
        edit.text = EMPTY_CSS_URL;
      }
    });
  }
  await urls.settle();
  if (edits.length === 0) return cssText;
  let result = '';
  let last = 0;
  for (const edit of edits) {
    result += cssText.slice(last, edit.index) + edit.text;
    last = edit.index + edit.length;
  }
  return result + cssText.slice(last);
};

// ── srcset rewriting ─────────────────────────────────────────────────────────

const isSrcsetSpace = (char: string): boolean => char === ' ' || char === '\t' || char === '\n' || char === '\r' || char === '\f';

/**
 * The candidates of a `srcset`, one at a time, as the HTML spec splits
 * them: a URL is a run of non-space characters, so the comma inside a
 * `data:` URL stays in it, and its descriptors run to the next comma.
 */
function* srcsetCandidates(srcset: string): Generator<{ url: string; descriptors: string }> {
  let i = 0;
  while (i < srcset.length) {
    while (i < srcset.length && (isSrcsetSpace(srcset.charAt(i)) || srcset.charAt(i) === ',')) i += 1;
    if (i >= srcset.length) return;
    const start = i;
    while (i < srcset.length && !isSrcsetSpace(srcset.charAt(i))) i += 1;
    if (srcset.charAt(i - 1) === ',') {
      // Trailing commas end the candidate; one backward walk drops them.
      let end = i;
      while (srcset.charAt(end - 1) === ',') end -= 1;
      yield { url: srcset.slice(start, end), descriptors: '' };
      continue;
    }
    const url = srcset.slice(start, i);
    const comma = srcset.indexOf(',', i);
    const end = comma === -1 ? srcset.length : comma;
    yield { url, descriptors: srcset.slice(i, end).trim() };
    i = end + 1;
  }
}

/** A `srcset` with its local candidates embedded, one after another. */
const rewriteSrcset = async (
  ctx: BundleContext,
  srcset: string,
  baseDir: string,
): Promise<string> => {
  const candidate = (url: string, descriptors: string) => (descriptors ? `${url} ${descriptors}` : url);
  const rewritten: string[] = [];
  for (const { url, descriptors } of examineEach(ctx, srcsetCandidates(srcset))) {
    if (!isInlinableUrl(url)) {
      rewritten.push(candidate(url, descriptors));
      continue;
    }
    try {
      rewritten.push(candidate(await ctx.readDataUri(ctx.local(baseDir, url).path), descriptors));
    } catch (error) {
      ctx.skip(error);
    }
  }
  return rewritten.join(', ');
};

// ── Scripts and media ────────────────────────────────────────────────────────

const isModuleScript = (script: Element): boolean =>
  (script.getAttribute('type') ?? '').trim().toLowerCase() === 'module';

/**
 * Keys for the module URLs of a page in workspace directory `dir`, equal
 * when the browser would treat them as one module were the workspace
 * served from its root: the URL resolveLocal gives a reference,
 * serialized as the browser does (`?q=é` is `?q=%C3%A9`, `lib//a.js`
 * isn't `lib/a.js`, `#x` makes another module). Equal keys name one file,
 * whose bytes every reference then shares. Like the lookup, an authored
 * `<base>` plays no part. A key holds how much of the page's directory
 * the URL shares and the rest, so it's about as long as the reference,
 * not the path.
 */
const moduleKeys = (dir: string): ((url: URL) => string) => {
  const pageDir = directoryUrl(dir) ?? '';
  return ({ href }) => {
    let shared = 0;
    const end = Math.min(href.length, pageDir.length);
    for (let at = 0; at < end && href[at] === pageDir[at]; at += 1) {
      if (href[at] === '/') shared = at + 1;
    }
    return `${shared} ${href.slice(shared)}`;
  };
};

// A module script resolves `import … from './x.js'` and `import('./x.js')`
// against its own URL, which in the preview is a `data:` URL or
// `about:srcdoc`, so local imports can't load. This only decides whether to
// tell the user so; it never rewrites code, and a match inside a string or
// comment just shows the hint needlessly.
// The parenthesis owns the whitespace after it, so no two `\s*` compete for
// one run: a long run that leads nowhere fails in linear time.
const LOCAL_IMPORT_HINT_RE = /\b(?:import|from)\s*(?:\(\s*)?['"`](?:\.{1,2})?\//;

// What each element pass below visits. Every rel is matched as a token,
// so `rel="preload prefetch"` is embedded or deferred like `rel="preload"`.
const STYLESHEET_SELECTOR = 'link[rel~="stylesheet"][href]';
const STYLE_SELECTOR = 'style';
const SCRIPT_SELECTOR = 'script[src]';
const MEDIA_SELECTOR = 'img[src], source[src], video[src], audio[src], video[poster], input[type="image"][src]';
const SRCSET_SELECTOR = '[srcset]';
const HINT_SELECTOR = 'link[rel~="preload"]';
const PRELOAD_SELECTOR = `${HINT_SELECTOR}[href]`;
// Hints that fetch their href as written: no pass rewrites them.
const OTHER_FETCH_HINT_SELECTOR = 'link[rel~="prefetch"], link[rel~="modulepreload"]';
const ASSET_SELECTOR = `link[rel~="icon"][href], link[rel~="apple-touch-icon"][href], link[rel~="mask-icon"][href], ${PRELOAD_SELECTOR}`;
// `URL(` is as much a url() as `url(`.
const INLINE_STYLE_SELECTOR = '[style*="url(" i]';
const ELEMENT_PASSES = [
  STYLESHEET_SELECTOR,
  STYLE_SELECTOR,
  SCRIPT_SELECTOR,
  MEDIA_SELECTOR,
  SRCSET_SELECTOR,
  ASSET_SELECTOR,
  INLINE_STYLE_SELECTOR,
];
// Most elements match no pass; one check rules them out.
const ANY_ELEMENT_PASS = ELEMENT_PASSES.join(', ');

// A page's form control named after a form property, such as
// `parentElement` or `attributes`, replaces that property on its form, and
// test DOMs do the same for an <img name> on the document. So every walk
// here goes through a TreeWalker, which follows the tree itself, and
// anything read from an element that may be a form comes from the
// prototype. Tag names are safe to compare: a replaced one matches no tag.

/**
 * The elements in `root` in document order, found one at a time, so
 * nothing is collected up front. The children of the element last
 * returned may change before the next is asked for. A template's content
 * is a separate fragment, not among its children.
 */
function* elementsIn(root: Document | DocumentFragment): Generator<Element> {
  const walker = document.createTreeWalker(root, NodeFilter.SHOW_ELEMENT);
  for (let node = walker.nextNode(); node; node = walker.nextNode()) yield node as Element;
}

/** The child elements of `parent`, listed before any is removed. */
const childElements = (parent: Element): Element[] => {
  const walker = document.createTreeWalker(parent, NodeFilter.SHOW_ELEMENT);
  const children: Element[] = [];
  for (let node = walker.firstChild(); node; node = walker.nextSibling()) children.push(node as Element);
  return children;
};

// DOMParser leaves a <template shadowrootmode> as an inert template, which
// no pass visits; the frame's parser attaches its content as a live shadow
// root. Any template with the attribute, or the older `shadowroot`, in any
// namespace or template, whatever its value, ends the build: checking
// what the frame would accept could disagree with it.
const SHADOW_ROOT_ATTRIBUTES = new Set(['shadowrootmode', 'shadowroot']);

const matches = (el: Element, selector: string): boolean => Element.prototype.matches.call(el, selector);
const attributesOf = (el: Element): NamedNodeMap => Reflect.get(Element.prototype, 'attributes', el) as NamedNodeMap;

const isAsciiLetter = (code: number): boolean => (code >= 65 && code <= 90) || (code >= 97 && code <= 122);

/** Throw TooManyElements if `html` has more than MAX_ELEMENTS apparent opening tags. */
const checkApparentTags = (html: string): void => {
  let tags = 0;
  for (let at = html.indexOf('<'); at !== -1; at = html.indexOf('<', at + 1)) {
    if (isAsciiLetter(html.charCodeAt(at + 1)) && ++tags > MAX_ELEMENTS) throw new TooManyElements();
  }
};

/**
 * Examine, in the page as written and before anything changes or is read,
 * one reference for each element pass that will visit each element, and
 * one for each inline module script, whose text is checked here for local
 * imports. Media deferral then takes elements away from later passes
 * without changing the count, and each pass's element list holds no more
 * than the budget. Each `imagesrcset` candidate of a preload hint, and the
 * href of a prefetch or modulepreload hint, counts as one more: no pass
 * rewrites them, but deferral compares each with the deferred media.
 * Every element counts against MAX_ELEMENTS, and its attributes against
 * MAX_ATTRIBUTE_CHARS, including those in template contents, nested ones
 * too, which are only counted: they're inert, and no pass visits them.
 * A declarative shadow root template, which wouldn't be inert, throws
 * DeclarativeShadowRoot. Returns whether an inline module script appears
 * to import local files.
 */
const examineElements = (ctx: BundleContext, doc: Document): boolean => {
  let importsLocal = false;
  let elements = 0;
  let attributeChars = 0;
  // Template contents still to count; each entry is a counted element's.
  const templates: DocumentFragment[] = [];
  const count = (el: Element) => {
    if (++elements > MAX_ELEMENTS) throw new TooManyElements();
    const isTemplate = el.localName === 'template';
    for (const attr of attributesOf(el)) {
      attributeChars += attr.name.length + attr.value.length;
      if (attributeChars > MAX_ATTRIBUTE_CHARS) throw new TooMuchAttributeText();
      if (isTemplate && SHADOW_ROOT_ATTRIBUTES.has(attr.localName)) throw new DeclarativeShadowRoot();
    }
    if (el instanceof HTMLTemplateElement) templates.push(el.content);
  };
  for (const el of elementsIn(doc)) {
    count(el);
    if (matches(el, ANY_ELEMENT_PASS)) ctx.examine(ELEMENT_PASSES.filter((selector) => matches(el, selector)).length);
    const isHint = el.localName === 'link' && matches(el, HINT_SELECTOR);
    // Deferral compares the href of each other fetching hint once.
    if (el.localName === 'link' && !isHint && el.hasAttribute('href') && matches(el, OTHER_FETCH_HINT_SELECTOR)) ctx.examine();
    const imagesrcset = isHint ? el.getAttribute('imagesrcset') : null;
    if (imagesrcset) {
      for (const _candidate of srcsetCandidates(imagesrcset)) ctx.examine();
    }
    if (el.localName === 'script' && !el.hasAttribute('src') && isModuleScript(el)) {
      ctx.examine();
      importsLocal ||= LOCAL_IMPORT_HINT_RE.test(el.textContent ?? '');
    }
  }
  for (let content = templates.pop(); content; content = templates.pop()) {
    for (const el of elementsIn(content)) count(el);
  }
  return importsLocal;
};

/**
 * Remove every HTML `<noscript>`, in template contents too, so the frame
 * parses the tree this build examines. DOMParser runs without scripting
 * and reads their content as markup; the frame runs scripts, so it reads
 * that content as text up to the first `</noscript>` and whatever follows
 * as markup, which can hide a `<base>` from it or show it a `<base>`,
 * preload hint or media this build never saw. With scripts running, the
 * frame never shows noscript content. Run after examineElements, which
 * bounds the walk.
 */
const removeNoscript = (doc: Document): void => {
  const found: Element[] = [];
  const roots: (Document | DocumentFragment)[] = [doc];
  for (let root = roots.pop(); root; root = roots.pop()) {
    for (const el of elementsIn(root)) {
      if (el instanceof HTMLTemplateElement) roots.push(el.content);
      else if (el.localName === 'noscript' && el.namespaceURI === 'http://www.w3.org/1999/xhtml') found.push(el);
    }
  }
  for (const el of found) el.remove();
};

const SPECIAL_SCHEMES = new Set(['ftp:', 'file:', 'http:', 'https:', 'ws:', 'wss:']);
const SCHEME_RE = /^[a-z][a-z0-9+.-]*:/i;

interface FrameBase {
  /** This document's base, which a `srcDoc` frame falls back to. */
  fallback: URL;
  /** The page's first `<base>` with an href, if that sets the base. */
  element: Element | null;
  /** The base the frame resolves remote URLs against once `element` is in. */
  base: URL;
}

/**
 * The bases the preview frame resolves remote URLs against: the first
 * `<base href>` in the page, resolved against the fallback, which for a
 * `srcDoc` frame is this document's base (the app's address). The page
 * holds no `<noscript>` by now, so it's the `<base>` the frame sees.
 */
const frameBase = (doc: Document): FrameBase => {
  let fallback: URL;
  try {
    fallback = new URL(document.baseURI);
  } catch {
    fallback = new URL('about:blank');
  }
  fallback.hash = '';
  for (const el of doc.getElementsByTagName('base')) {
    if (el.namespaceURI !== 'http://www.w3.org/1999/xhtml' || !el.hasAttribute('href')) continue;
    let base: URL;
    try {
      base = new URL(el.getAttribute('href') ?? '', fallback);
    } catch {
      break;
    }
    // As the HTML standard sets a frozen base URL: an href that isn't a
    // URL, or is a data: or javascript: one, leaves the fallback in place,
    // and later <base> elements stay ignored.
    if (base.protocol === 'data:' || base.protocol === 'javascript:') break;
    base.hash = '';
    return { fallback, element: el, base };
  }
  return { fallback, element: null, base: fallback };
};

/** A remote URL whose resolution depends on more of the base than remoteKeys compares. */
const UNKNOWN = Symbol('unknown');
/** What remoteKeys returns: a key, null for a URL that's never fetched, or UNKNOWN. */
type RemoteKey = string | null | typeof UNKNOWN;
// Keys on the base's own scheme and authority start with ON_BASE and leave
// those out; the base's own address is SELF. Other keys on the base's
// scheme start with SAME_SCHEME and leave the scheme out. Serialized URLs
// hold none of these.
const ON_BASE = '\u0000';
const SELF = '\u0001';
const SAME_SCHEME = '\u0003';
const SYNTHETIC_HOST = 'h.invalid';
// Non-special schemes all parse alike, so a short one stands in for the
// base's, which may be as long as the author wrote it.
const SYNTHETIC_SCHEME = 'x:';
// Keys of local references, by workspace path.
const LOCAL_KEY = '\u0002';
// A URL that needs the base's path is resolved against the whole base only
// while the base is this short, and only for this many base characters per
// build, so a long or repeated base can't multiply the work.
const MAX_RESOLVED_BASE = 2048;
const RESOLVED_BASE_BUDGET = 1 << 22;

/**
 * The scheme an `http:` fetch may become: an `upgrade-insecure-requests`
 * policy, or a browser's own mixed-content upgrade, fetches it as
 * `https:`, port 80 as 443 and any other port kept.
 */
const upgradedScheme = (scheme: string): string => (scheme === 'http:' ? 'https:' : scheme);

/**
 * Keys for remote URLs, equal when the frame would fetch the same URL from
 * `base`, or might once `http:` is upgraded: browser serialization with
 * the fragment dropped (it's never sent), the query kept, and `http:`
 * keyed as the `https:` URL it may become, so an http hint matches an
 * https source and the reverse. The base is parsed once here; a reference is
 * parsed on its own or against a short base standing in for this one, and
 * its key never copies the base, not even its scheme, so a long
 * `<base href>` costs nothing per reference. The forms that need the base's
 * path (`x`, `?q`, `http:x` on an http base) are resolved against the
 * whole base within the budget above, and are UNKNOWN past it.
 *
 * Such a form always lands on the base's scheme, and on its authority too
 * when keys leave that out, so `mayBe(key)` tells whether an UNKNOWN could
 * be `key`. `key(ref, reachMatters)`: with `reachMatters` false, such a
 * form returns null unresolved; the caller knows nothing it could be
 * matters.
 */
const remoteKeys = (base: URL): {
  key: (ref: string, reachMatters?: boolean) => RemoteKey;
  keyOf: (url: URL) => string;
  mayBe: (key: string) => boolean;
} => {
  // References resolve against the base as written; keys are of the
  // upgraded URL, which differs from it only in scheme and an explicit
  // port 443.
  const scheme = base.protocol;
  const keyScheme = upgradedScheme(scheme);
  const special = SPECIAL_SCHEMES.has(scheme);
  const hasAuthority = base.href.startsWith(`${scheme}//`);
  const userinfo = base.username || base.password
    ? `${base.username}${base.password ? `:${base.password}` : ''}@`
    : '';
  const writtenAuthority = hasAuthority ? `//${userinfo}${base.host}` : '';
  const host = keyScheme !== scheme && base.port === '443' ? base.hostname : base.host;
  // Everything after the scheme that ON_BASE leaves out.
  const authority = hasAuthority ? `//${userinfo}${host}` : '';
  const baseRest = base.href.slice(scheme.length);
  const baseTail = baseRest.slice(writtenAuthority.length);
  // A file: base keeps its drive letter for root paths; don't model that.
  const comparable = baseRest.startsWith(writtenAuthority) && scheme !== 'file:';
  // Only a base without an authority can have an opaque path; one with an
  // authority and an empty path (`custom://host`) still takes `/x`.
  const hierarchical = hasAuthority || base.pathname.startsWith('/');
  const pathScheme = special ? scheme : SYNTHETIC_SCHEME;
  const pathBasePrefix = hasAuthority ? `${pathScheme}//${SYNTHETIC_HOST}` : pathScheme;

  const tailKey = (tail: string): string => (tail === baseTail ? SELF : ON_BASE + tail);
  // `url` as parsed, its scheme `carried`: the base's, or the stand-in for it.
  const keyFor = (url: URL, carried: string): string => {
    url.hash = '';
    if (url.protocol === 'http:') url.protocol = 'https:';
    const { href } = url;
    const prefix = upgradedScheme(carried);
    if (!href.startsWith(prefix)) return href;
    const rest = href.slice(prefix.length);
    const onBase = comparable && rest.startsWith(authority) && (hasAuthority
      ? rest.length === authority.length || rest[authority.length] === '/' || rest[authority.length] === '?'
      : !rest.startsWith('//'));
    return onBase ? tailKey(rest.slice(authority.length)) : SAME_SCHEME + rest;
  };
  const keyOf = (url: URL): string => keyFor(url, scheme);
  const mayBe = (k: string): boolean =>
    k === SELF || k.startsWith(ON_BASE) || (!comparable && k.startsWith(SAME_SCHEME));

  let budget = RESOLVED_BASE_BUDGET;
  const resolved = (text: string): RemoteKey => {
    if (base.href.length > MAX_RESOLVED_BASE || budget < base.href.length) return UNKNOWN;
    budget -= base.href.length;
    try {
      return keyOf(new URL(text, base));
    } catch {
      return null;
    }
  };

  const key = (ref: string, reachMatters = true): RemoteKey => {
    const full = urlText(ref);
    let text = full;
    const refScheme = SCHEME_RE.exec(text)?.[0].toLowerCase();
    if (refScheme && !(special && refScheme === scheme)) {
      try {
        return keyOf(new URL(text));
      } catch {
        return null;
      }
    }
    // On a special base, `http:/x` is `/x` and `http://h/x` is `//h/x`.
    if (refScheme) text = text.slice(refScheme.length);
    if (text === '' || text.startsWith('#')) return SELF;
    const isSlash = (at: number) => text[at] === '/' || (special && text[at] === '\\');
    if (!isSlash(0)) return reachMatters ? resolved(full) : null;
    if (!hierarchical) return null;
    try {
      const url = new URL(text, `${pathBasePrefix}/`);
      // `//host/x` takes only the scheme from the base.
      if (isSlash(1)) return keyFor(url, pathScheme);
      if (!comparable) return reachMatters ? resolved(full) : null;
      url.hash = '';
      return tailKey(url.href.slice(pathBasePrefix.length));
    } catch {
      return null;
    }
  };
  return { key, keyOf, mayBe };
};

/**
 * `<video>`/`<audio>` with `preload="none"` (and no `autoplay`) with any
 * local source: the author asked not to fetch them up front, so instead of
 * embedding megabytes of base64, drop the element's whole source list, its
 * `src` and every `<source>` child, remote ones too. Otherwise playing it
 * would fall through to a remote source before the local one is embedded.
 * The poster still renders; the viewer offers to embed them on request,
 * which keeps the list as written. A preload, prefetch or modulepreload
 * hint that may fetch one of those sources goes too, or it would fetch it
 * anyway. Returns how many elements were deferred.
 */
const deferOnDemandMedia = (doc: Document, baseDir: string): number => {
  const { fallback, element: baseElement, base } = frameBase(doc);
  const { key: baseKey, keyOf, mayBe } = remoteKeys(base);
  // The fallback is the app's short address, so it's resolved against whole.
  const fallbackKey = (ref: string): RemoteKey => {
    try {
      return keyOf(new URL(ref, fallback));
    } catch {
      return null;
    }
  };
  // Where the frame may fetch `ref` as a URL. With a <base>, against the
  // fallback too: a hint is fetched as it's inserted, before the base
  // exists, and the frame ignores the base under a `base-uri` policy, the
  // page's or one the frame inherits, which this build can't fully know.
  const urlKeys = (ref: string, reachMatters = true): RemoteKey[] =>
    baseElement ? [baseKey(ref, reachMatters), fallbackKey(ref)] : [fallbackKey(ref)];

  let deferred = 0;
  const deferredKeys = new Set<string>();
  let unknownDeferred = false;
  // A local `src` or `href` is embedded or removed, never fetched as a URL;
  // one that names no file is removed and has no key.
  const localKey = (ref: string): string | null => {
    const target = resolveLocal(baseDir, ref);
    return target && LOCAL_KEY + target.path;
  };
  const isDeferredFile = (ref: string): boolean => {
    const key = localKey(ref);
    return key !== null && deferredKeys.has(key);
  };
  for (const media of elementsIn(doc)) {
    if (media.localName !== 'video' && media.localName !== 'audio') continue;
    const preload = (media.getAttribute('preload') ?? '').trim().toLowerCase();
    if (preload !== 'none' || media.hasAttribute('autoplay')) continue;
    const sources = [media.getAttribute('src')];
    const children = childElements(media);
    for (const child of children) {
      if (child.localName === 'source') sources.push(child.getAttribute('src'));
    }
    if (!sources.some(isInlinableUrl)) continue;
    for (const src of sources) {
      if (!src) continue;
      for (const key of isInlinableUrl(src) ? [localKey(src)] : urlKeys(src)) {
        if (key === UNKNOWN) unknownDeferred = true;
        else if (key !== null) deferredKeys.add(key);
      }
    }
    media.removeAttribute('src');
    for (const child of children) {
      if (child.localName === 'source') child.remove();
    }
    deferred += 1;
  }
  if (deferred === 0) return deferred;

  // A URL that can't be compared counts as any it may be: an UNKNOWN hint
  // as each deferred key it may be, an UNKNOWN deferred source as each
  // hint. When none of those is deferred, such a hint needs no resolving.
  const reachMatters = unknownDeferred || [...deferredKeys].some(mayBe);
  const fetchesDeferred = (ref: string): boolean =>
    urlKeys(ref, reachMatters).some((key) => key === UNKNOWN
      || (key !== null && (deferredKeys.has(key) || (unknownDeferred && mayBe(key)))));
  // A candidate, like the href of a hint no pass rewrites, is fetched as
  // written, so a relative one naming a deferred local file asks for that
  // media too, wherever it resolves.
  const candidateFetchesDeferred = (ref: string): boolean =>
    (isInlinableUrl(ref) && isDeferredFile(ref)) || fetchesDeferred(ref);
  for (const link of elementsIn(doc)) {
    if (link.localName !== 'link') continue;
    const isPreload = link.matches(HINT_SELECTOR);
    if (!isPreload && !link.matches(OTHER_FETCH_HINT_SELECTOR)) continue;
    // A preload hint's local href is embedded or removed; any other is
    // fetched. A responsive preload hint fetches one candidate of
    // `imagesrcset`, with href among them as the default, and is never
    // rewritten, so each candidate resolves as written. Taking out only the
    // deferred ones would let another, or href, be chosen instead, so the
    // hint loses all three.
    const href = link.getAttribute('href');
    let drop = !!href && (isPreload && isInlinableUrl(href)
      ? isDeferredFile(href)
      : candidateFetchesDeferred(href));
    const imagesrcset = isPreload ? link.getAttribute('imagesrcset') : null;
    if (!drop && imagesrcset) {
      for (const { url } of srcsetCandidates(imagesrcset)) {
        if (candidateFetchesDeferred(url)) {
          drop = true;
          break;
        }
      }
    }
    if (drop) {
      link.removeAttribute('href');
      link.removeAttribute('imagesrcset');
      link.removeAttribute('imagesizes');
    }
  }
  return deferred;
};

// ── Main entry point ─────────────────────────────────────────────────────────

export interface HtmlBundleOptions {
  /** Embed `preload="none"` local media too (default false: defer it). */
  includeOnDemandMedia?: boolean;
  /** Abort to stop starting reads; the promise then rejects with AbortError. */
  signal?: AbortSignal;
  /**
   * JavaScript appended as the last element of `<body>`. Added through the
   * DOM, so text inside the page can't change where it lands. Must not
   * contain `</script`.
   */
  bodyScript?: string;
}

export type HtmlBundle =
  | {
    status: 'ready';
    /** The self-contained document for `srcDoc`. */
    html: string;
    /** Workspace paths that are referenced but couldn't be read. */
    failedPaths: string[];
    /** References left out because a size or file-count limit was hit. */
    omittedCount: number;
    /** `preload="none"` media elements whose local sources weren't embedded. */
    onDemandMediaCount: number;
    /** A module script appears to import other files, which can't load here. */
    mayImportLocalModules: boolean;
  }
  | {
    /**
     * No preview: the page is too complex to prepare, or preparing it
     * failed. Never the page as written, whose local references would
     * resolve against the app's own address.
     */
    status: 'unavailable';
    /** A sentence for the viewer saying why. */
    error: string;
  };

/**
 * Inline every local resource an HTML artifact references and return a
 * single self-contained HTML string suitable for an isolated `srcDoc`
 * iframe, plus what couldn't be embedded. `htmlPath` is the artifact's
 * workspace-relative path (e.g. `reports/2026-05-31.html`); sibling
 * resources resolve against its directory. Rejects only when `signal`
 * aborts; any other failure returns `status: 'unavailable'`.
 */
export async function bundleHtmlForPreview(
  workspaceId: string,
  htmlPath: string,
  rawHtml: string,
  options: HtmlBundleOptions = {},
): Promise<HtmlBundle> {
  const { includeOnDemandMedia = false, signal, bodyScript } = options;
  throwIfAborted(signal);
  if (typeof rawHtml !== 'string' || rawHtml.length === 0) {
    return { status: 'ready', html: '', failedPaths: [], omittedCount: 0, onDemandMediaCount: 0, mayImportLocalModules: false };
  }

  try {
    const ctx = createContext(workspaceId, signal);
    const baseDir = dirname(htmlPath);
    checkApparentTags(rawHtml);
    const doc = new DOMParser().parseFromString(rawHtml, 'text/html');
    // Every element list below is examined here first, whatever the mode.
    let mayImportLocalModules = examineElements(ctx, doc);
    removeNoscript(doc);
    const onDemandMediaCount = includeOnDemandMedia ? 0 : deferOnDemandMedia(doc, baseDir);
    // Taken before stylesheets become <style> elements, whose CSS is
    // already resolved against its own file.
    const styleBlocks = doc.querySelectorAll<HTMLStyleElement>(STYLE_SELECTOR);

    // Stylesheets, style blocks and style attributes are walked one at a
    // time; the reference operations inside each share the build's slots.
    // Stylesheets: <link rel="stylesheet" href> → inlined <style>.
    for (const link of doc.querySelectorAll<HTMLLinkElement>(STYLESHEET_SELECTOR)) {
      const href = link.getAttribute('href');
      if (!isInlinableUrl(href)) continue;
      try {
        const css = await stylesheetCss(ctx, ctx.local(baseDir, href).path, 0);
        const style = doc.createElement('style');
        // Preserve a media constraint if the original <link> carried one.
        const media = link.getAttribute('media');
        if (media) style.setAttribute('media', media);
        style.textContent = css;
        link.replaceWith(style);
      } catch (error) {
        ctx.skip(error);
        link.removeAttribute('href');
      }
    }

    // Inline <style> blocks: resolve their url()/@import against the HTML dir.
    for (const style of styleBlocks) {
      const css = style.textContent;
      if (css) style.textContent = await inlineCss(ctx, css, baseDir, 0);
    }

    // Scripts: point `src` at a data: URL and keep the element with every
    // attribute (defer, async, type, nomodule, integrity, …), so the browser
    // schedules it exactly as authored. The code never enters the markup, so
    // a `</script>` inside it can't end the element early.
    const importsLocalModules = new Map<string, boolean>();
    // A module runs once per URL, so two files with the same bytes would
    // share one data: URL and the second would never run. Each module URL
    // gets its own fragment, `#m1`, `#m2`, …, numbered in page order and
    // saying nothing about the path, and one data: URL that every
    // reference to it shares, read once, charged at each use and failing
    // together, so it still runs once.
    const moduleIds = new Map<string, string>();
    const moduleUrls = new Map<string, Promise<string>>();
    const moduleKey = moduleKeys(baseDir);
    const scripts = operations(ctx);
    for (const script of doc.querySelectorAll<HTMLScriptElement>(SCRIPT_SELECTOR)) {
      const src = script.getAttribute('src');
      if (!isInlinableUrl(src)) continue;
      const target = resolveLocal(baseDir, src);
      const isModule = isModuleScript(script);
      const key = isModule && target ? moduleKey(target.url) : null;
      const fragment = key === null ? '' : moduleIds.get(key) ?? `#m${moduleIds.size + 1}`;
      if (key !== null) moduleIds.set(key, fragment);
      await scripts.start(async () => {
        try {
          const { path } = target ?? ctx.local(baseDir, src);
          let url = key === null ? undefined : moduleUrls.get(key);
          if (url) {
            script.setAttribute('src', ctx.charge(await url));
          } else {
            // The fragment is charged with the code it labels.
            url = ctx.read(path).then(({ base64 }) => ctx.embed('data:text/javascript;charset=utf-8;base64,', base64 + fragment));
            if (key !== null) moduleUrls.set(key, url);
            script.setAttribute('src', await url);
          }
          if (isModule) {
            const { base64 } = await ctx.read(path);
            let imports = importsLocalModules.get(path);
            if (imports === undefined) {
              imports = LOCAL_IMPORT_HINT_RE.test(base64ToText(base64));
              importsLocalModules.set(path, imports);
            }
            if (imports) mayImportLocalModules = true;
          }
        } catch (error) {
          ctx.skip(error);
          // An empty inline script runs nothing; text beside a `src` never
          // ran either.
          script.removeAttribute('src');
          script.textContent = '';
        }
      });
    }
    await scripts.settle();

    // Media `src`/`poster` attributes → data URIs, one after the other.
    const mediaSources = operations(ctx);
    for (const el of doc.querySelectorAll<HTMLElement>(MEDIA_SELECTOR)) {
      const attrs = ['src', 'poster'].filter((attr) => isInlinableUrl(el.getAttribute(attr)));
      if (attrs.length === 0) continue;
      await mediaSources.start(async () => {
        for (const attr of attrs) {
          try {
            el.setAttribute(attr, await ctx.readDataUri(ctx.local(baseDir, el.getAttribute(attr) ?? '').path));
          } catch (error) {
            ctx.skip(error);
            // A `<source>` without `src` fires an error event; drop it whole.
            if (el.localName === 'source' && attr === 'src') el.remove();
            else el.removeAttribute(attr);
          }
        }
      });
    }
    await mediaSources.settle();

    // `srcset` (responsive images and <picture><source>).
    const srcsets = operations(ctx);
    for (const el of doc.querySelectorAll<HTMLElement>(SRCSET_SELECTOR)) {
      const srcset = el.getAttribute('srcset');
      if (!srcset) continue;
      await srcsets.start(async () => {
        el.setAttribute('srcset', await rewriteSrcset(ctx, srcset, baseDir));
      });
    }
    await srcsets.settle();

    // Favicons, apple-touch-icons, and preload hints → data URIs.
    const assets = operations(ctx);
    for (const link of doc.querySelectorAll<HTMLLinkElement>(ASSET_SELECTOR)) {
      const href = link.getAttribute('href');
      if (!isInlinableUrl(href)) continue;
      await assets.start(async () => {
        try {
          link.setAttribute('href', await ctx.readDataUri(ctx.local(baseDir, href).path));
        } catch (error) {
          ctx.skip(error);
          link.removeAttribute('href');
        }
      });
    }
    await assets.settle();

    // Inline `style="…url(…)…"` attributes (e.g. hero background images).
    for (const el of doc.querySelectorAll<HTMLElement>(INLINE_STYLE_SELECTOR)) {
      const inlineStyle = el.getAttribute('style');
      if (inlineStyle) el.setAttribute('style', await inlineCss(ctx, inlineStyle, baseDir, 0));
    }

    // Reads already in flight finish after a cancel; skip serializing.
    throwIfAborted(signal);
    if (bodyScript) {
      const script = doc.createElement('script');
      script.textContent = bodyScript;
      (doc.body ?? doc.documentElement).append(script);
    }

    const doctype = doc.doctype ? `<!DOCTYPE ${doc.doctype.name}>\n` : '<!DOCTYPE html>\n';
    return {
      status: 'ready',
      html: doctype + doc.documentElement.outerHTML,
      failedPaths: ctx.failedPaths(),
      omittedCount: ctx.omittedCount(),
      onDemandMediaCount,
      mayImportLocalModules,
    };
  } catch (error) {
    if (signal?.aborted) throw abortError();
    if (error instanceof TooManyElements) {
      return {
        status: 'unavailable',
        error: `This page has more than ${MAX_ELEMENTS.toLocaleString('en-US')} elements, too many to preview.`,
      };
    }
    if (error instanceof TooMuchAttributeText) {
      return {
        status: 'unavailable',
        error: `This page’s attributes hold more than ${MAX_ATTRIBUTE_CHARS.toLocaleString('en-US')} characters, too many to preview.`,
      };
    }
    if (error instanceof DeclarativeShadowRoot) {
      return {
        status: 'unavailable',
        error: 'This page uses declarative shadow DOM (<template shadowrootmode>), whose contents the preview can’t prepare.',
      };
    }
    if (error instanceof TooManyReferences) {
      return {
        status: 'unavailable',
        error: `This page has more than ${MAX_REFERENCES.toLocaleString('en-US')} references to files, too many to preview.`,
      };
    }
    return {
      status: 'unavailable',
      error: `The preview couldn’t be prepared (${error instanceof Error ? error.message : String(error)}).`,
    };
  }
}
