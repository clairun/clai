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
 * bounds the whole document and a reference budget bounds the work; a page
 * past it gets no preview. The result drops straight into the existing
 * `srcDoc` with the security model unchanged.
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

/** Strip a `?query` / `#fragment` suffix used for cache-busting fonts etc. */
const stripQuery = (url: string): string => {
  const cut = url.search(/[?#]/);
  return cut === -1 ? url : url.slice(0, cut);
};

/**
 * Whether a URL points at a local sibling we can inline. Rejects empty
 * values, in-page anchors, root-absolute paths, and anything carrying a URL
 * scheme (`http:`, `https:`, `data:`, `blob:`, `mailto:`, protocol-relative
 * `//…`, …).
 */
const isInlinableUrl = (url: string | null | undefined): url is string => {
  if (!url) return false;
  const u = url.trim();
  if (u === '' || u.startsWith('#') || u.startsWith('/')) return false;
  // Any leading `scheme:` (or protocol-relative `//`, caught above) is remote.
  if (/^[a-z][a-z0-9+.-]*:/i.test(u)) return false;
  return true;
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
/** References handled at once; the next ones start when these settle. */
const REFERENCE_BATCH = 64;

// ── Bundle context ───────────────────────────────────────────────────────────

/** A reference left out because embedding it would pass a limit. */
class OverLimit extends Error {}

/** The page has more references than MAX_REFERENCES; ends the build. */
class TooManyReferences extends Error {}

const abortError = (): Error => new DOMException('The preview build was cancelled.', 'AbortError');

const throwIfAborted = (signal: AbortSignal | undefined): void => {
  if (signal?.aborted) throw abortError();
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
  /** Count `count` examined references, or throw TooManyReferences. */
  examine: (count?: number) => void;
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
  let active = 0;
  const waiting: (() => void)[] = [];

  const acquire = async (): Promise<void> => {
    while (active >= MAX_CONCURRENT_READS) {
      await new Promise<void>((resolve) => waiting.push(resolve));
    }
    active += 1;
  };
  const release = (): void => {
    active -= 1;
    waiting.shift()?.();
  };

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
      await acquire();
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
        release();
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
    examine: (count = 1) => {
      examined += count;
      if (examined > MAX_REFERENCES) {
        exhausted = true;
        throw new TooManyReferences();
      }
    },
    skip: (error) => {
      throwIfAborted(signal);
      if (error instanceof TooManyReferences) throw error;
      if (error instanceof OverLimit) omitted += 1;
    },
    failedPaths: () => [...failed],
    omittedCount: () => omitted,
  };
};

// ── Batched reference processing ─────────────────────────────────────────────

/** `items` one at a time, each examined against the reference budget first. */
function* examineEach<T>(ctx: BundleContext, items: Iterable<T>): Generator<T> {
  for (const item of items) {
    ctx.examine();
    yield item;
  }
}

/**
 * Start `task` for each item in order, with at most REFERENCE_BATCH tasks
 * pending. `items` is consumed lazily; `task` returns null for an item it
 * leaves alone.
 */
const inBatches = async <T>(
  items: Iterable<T>,
  task: (item: T) => Promise<void> | null,
): Promise<void> => {
  let pending: Promise<void>[] = [];
  try {
    for (const item of items) {
      const started = task(item);
      if (!started) continue;
      pending.push(started);
      if (pending.length >= REFERENCE_BATCH) {
        await Promise.all(pending);
        pending = [];
      }
    }
  } catch (error) {
    // The build is over; tasks still running must not reject unobserved.
    for (const started of pending) void started.catch(() => undefined);
    throw error;
  }
  await Promise.all(pending);
};

/**
 * Replace matches of the global `regex` in `input` with what `replace`
 * resolves to. Matches are found and examined one at a time; `replace`
 * returns null to keep a match as written.
 */
const replaceAsync = async (
  ctx: BundleContext,
  input: string,
  regex: RegExp,
  replace: (match: RegExpMatchArray) => Promise<string> | null,
): Promise<string> => {
  const edits: { index: number; length: number; text: string }[] = [];
  await inBatches(examineEach(ctx, input.matchAll(regex)), (match) => {
    const replacement = replace(match);
    if (!replacement) return null;
    return replacement.then((text) => {
      edits.push({ index: match.index ?? 0, length: match[0].length, text });
    });
  });
  if (edits.length === 0) return input;
  edits.sort((a, b) => a.index - b.index);
  let result = '';
  let last = 0;
  for (const edit of edits) {
    result += input.slice(last, edit.index) + edit.text;
    last = edit.index + edit.length;
  }
  return result + input.slice(last);
};

// ── CSS inlining (handles @import and url(), recursively) ────────────────────

// `url(x)`, `url('x')` or `url("x")`. A bare URL holds no space, quote or
// parenthesis, so no two repetitions here can match the same characters.
const CSS_URL = String.raw`url\(\s*(?:"([^"]*)"|'([^']*)'|([^\s"'()]+))\s*\)`;
// `@import "x";`, `@import url(x) screen;` or a `url(x)` anywhere else, in
// one forward scan: inlined text is never scanned again by the file that
// imports it. An attempt that fails stops at the next quote, parenthesis,
// space, `;`, `{` or `@`, so malformed CSS is scanned in linear time.
const CSS_REFERENCE_RE = new RegExp(String.raw`@import\s+(?:${CSS_URL}|"([^"]*)"|'([^']*)')[^;{@]*;|${CSS_URL}`, 'gi');

const MAX_CSS_DEPTH = 8;

// A local reference left in the page would resolve against the app's own
// address (a `srcDoc` frame's base URL is its parent's), never the
// workspace, so whatever isn't embedded is taken out instead: CSS gets an
// empty `data:` URL, elements lose the attribute.
const EMPTY_CSS_URL = 'url("data:,")';

/** CSS with its @imports inlined in place and its url()s as data URIs. */
const inlineCss = (
  ctx: BundleContext,
  cssText: string,
  cssDir: string,
  depth: number,
): Promise<string> =>
  replaceAsync(ctx, cssText, CSS_REFERENCE_RE, (match) => {
    // Only the groups of the form that matched are set.
    const url = match.slice(1).find(Boolean);
    if (!isInlinableUrl(url)) return null;
    const path = joinPath(cssDir, stripQuery(url));
    const isImport = match[0].startsWith('@');
    return (async () => {
      try {
        if (!isImport) return `url("${await ctx.readDataUri(path)}")`;
        // The imported file's url()s resolve against its own directory.
        if (depth >= MAX_CSS_DEPTH) throw new OverLimit();
        return await inlineCss(ctx, await ctx.readText(path), dirname(path), depth + 1);
      } catch (error) {
        ctx.skip(error);
        return isImport ? '' : EMPTY_CSS_URL;
      }
    })();
  });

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

const rewriteSrcset = async (
  ctx: BundleContext,
  srcset: string,
  baseDir: string,
): Promise<string> => {
  const candidate = (url: string, descriptors: string) => (descriptors ? `${url} ${descriptors}` : url);
  const rewritten: (string | null)[] = [];
  await inBatches(examineEach(ctx, srcsetCandidates(srcset)), ({ url, descriptors }) => {
    const slot = rewritten.push(candidate(url, descriptors)) - 1;
    if (!isInlinableUrl(url)) return null;
    return (async () => {
      try {
        rewritten[slot] = candidate(await ctx.readDataUri(joinPath(baseDir, stripQuery(url))), descriptors);
      } catch (error) {
        ctx.skip(error);
        rewritten[slot] = null;
      }
    })();
  });
  return rewritten.filter((entry) => entry !== null).join(', ');
};

// ── Scripts and media ────────────────────────────────────────────────────────

const isModuleScript = (script: Element): boolean =>
  (script.getAttribute('type') ?? '').trim().toLowerCase() === 'module';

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
const PRELOAD_SELECTOR = 'link[rel~="preload"][href]';
const ASSET_SELECTOR = `link[rel~="icon"][href], link[rel~="apple-touch-icon"][href], link[rel~="mask-icon"][href], ${PRELOAD_SELECTOR}`;
const INLINE_STYLE_SELECTOR = '[style*="url("]';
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

/**
 * The elements under `root` in document order, found one at a time, so
 * nothing is collected up front. The children of the element last
 * returned may change before the next is asked for.
 */
function* elementsIn(root: Element): Generator<Element> {
  let el: Element | null = root;
  while (el) {
    yield el;
    let next: Element | null = el.firstElementChild;
    for (let at: Element | null = el; !next && at && at !== root; at = at.parentElement) {
      next = at.nextElementSibling;
    }
    el = next;
  }
}

/**
 * Examine, in the page as written and before anything changes or is read,
 * one reference for each element pass that will visit each element, and
 * one for each inline module script, whose text is checked here for local
 * imports. Media deferral then takes elements away from later passes
 * without changing the count, and each pass's element list holds no more
 * than the budget. Returns whether an inline module script appears to
 * import local files.
 */
const examineElements = (ctx: BundleContext, doc: Document): boolean => {
  let importsLocal = false;
  for (const el of elementsIn(doc.documentElement)) {
    if (el.matches(ANY_ELEMENT_PASS)) ctx.examine(ELEMENT_PASSES.filter((selector) => el.matches(selector)).length);
    if (el.localName === 'script' && !el.hasAttribute('src') && isModuleScript(el)) {
      ctx.examine();
      importsLocal ||= LOCAL_IMPORT_HINT_RE.test(el.textContent ?? '');
    }
  }
  return importsLocal;
};

/**
 * `<video>`/`<audio>` with `preload="none"` (and no `autoplay`) whose
 * sources are local files: the author asked not to fetch them up front, so
 * drop their local `src` and `<source>` children instead of embedding
 * megabytes of base64. A `<source>` without `src` would fire an error
 * event, so it goes entirely. The poster still renders; the viewer offers to
 * embed them on request. A preload hint for one of those files loses its
 * `href` too, or it would embed the file anyway. Returns how many elements
 * were deferred.
 */
const deferOnDemandMedia = (doc: Document, baseDir: string): number => {
  let deferred = 0;
  const deferredPaths = new Set<string>();
  for (const media of elementsIn(doc.documentElement)) {
    if (media.localName !== 'video' && media.localName !== 'audio') continue;
    const preload = (media.getAttribute('preload') ?? '').trim().toLowerCase();
    if (preload !== 'none' || media.hasAttribute('autoplay')) continue;
    let local = 0;
    const src = media.getAttribute('src');
    if (isInlinableUrl(src)) {
      deferredPaths.add(joinPath(baseDir, stripQuery(src)));
      media.removeAttribute('src');
      local += 1;
    }
    // Walked one sibling at a time: a removed child must not end the walk.
    let child = media.firstElementChild;
    while (child) {
      const next = child.nextElementSibling;
      const childSrc = child.localName === 'source' ? child.getAttribute('src') : null;
      if (isInlinableUrl(childSrc)) {
        deferredPaths.add(joinPath(baseDir, stripQuery(childSrc)));
        child.remove();
        local += 1;
      }
      child = next;
    }
    if (local > 0) deferred += 1;
  }
  if (deferredPaths.size === 0) return deferred;
  for (const link of doc.querySelectorAll(PRELOAD_SELECTOR)) {
    const href = link.getAttribute('href');
    if (isInlinableUrl(href) && deferredPaths.has(joinPath(baseDir, stripQuery(href)))) {
      link.removeAttribute('href');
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
    const doc = new DOMParser().parseFromString(rawHtml, 'text/html');
    // Every element list below is examined here first, whatever the mode.
    let mayImportLocalModules = examineElements(ctx, doc);
    const onDemandMediaCount = includeOnDemandMedia ? 0 : deferOnDemandMedia(doc, baseDir);
    // Taken before stylesheets become <style> elements, whose CSS is
    // already resolved against its own file.
    const styleBlocks = doc.querySelectorAll<HTMLStyleElement>(STYLE_SELECTOR);

    // Stylesheets: <link rel="stylesheet" href> → inlined <style>.
    await inBatches(doc.querySelectorAll<HTMLLinkElement>(STYLESHEET_SELECTOR), (link) => {
      const href = link.getAttribute('href');
      if (!isInlinableUrl(href)) return null;
      const path = joinPath(baseDir, stripQuery(href));
      return (async () => {
        try {
          const css = await inlineCss(ctx, await ctx.readText(path), dirname(path), 0);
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
      })();
    });

    // Inline <style> blocks: resolve their url()/@import against the HTML dir.
    await inBatches(styleBlocks, (style) => {
      const css = style.textContent;
      if (!css) return null;
      return (async () => {
        style.textContent = await inlineCss(ctx, css, baseDir, 0);
      })();
    });

    // Scripts: point `src` at a data: URL and keep the element with every
    // attribute (defer, async, type, nomodule, integrity, …), so the browser
    // schedules it exactly as authored. The code never enters the markup, so
    // a `</script>` inside it can't end the element early.
    const importsLocalModules = new Map<string, boolean>();
    await inBatches(doc.querySelectorAll<HTMLScriptElement>(SCRIPT_SELECTOR), (script) => {
      const src = script.getAttribute('src');
      if (!isInlinableUrl(src)) return null;
      const path = joinPath(baseDir, stripQuery(src));
      return (async () => {
        try {
          const { base64 } = await ctx.read(path);
          script.setAttribute('src', ctx.embed('data:text/javascript;charset=utf-8;base64,', base64));
          if (isModuleScript(script)) {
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
      })();
    });

    // Media `src`/`poster` attributes → data URIs.
    await inBatches(doc.querySelectorAll<HTMLElement>(MEDIA_SELECTOR), (el) => {
      const attrs = ['src', 'poster'].filter((attr) => isInlinableUrl(el.getAttribute(attr)));
      if (attrs.length === 0) return null;
      return (async () => {
        for (const attr of attrs) {
          try {
            el.setAttribute(attr, await ctx.readDataUri(joinPath(baseDir, stripQuery(el.getAttribute(attr) ?? ''))));
          } catch (error) {
            ctx.skip(error);
            // A `<source>` without `src` fires an error event; drop it whole.
            if (el.localName === 'source' && attr === 'src') el.remove();
            else el.removeAttribute(attr);
          }
        }
      })();
    });

    // `srcset` (responsive images and <picture><source>).
    await inBatches(doc.querySelectorAll<HTMLElement>(SRCSET_SELECTOR), (el) => {
      const srcset = el.getAttribute('srcset');
      if (!srcset) return null;
      return (async () => {
        el.setAttribute('srcset', await rewriteSrcset(ctx, srcset, baseDir));
      })();
    });

    // Favicons, apple-touch-icons, and preload hints → data URIs.
    await inBatches(doc.querySelectorAll<HTMLLinkElement>(ASSET_SELECTOR), (link) => {
      const href = link.getAttribute('href');
      if (!isInlinableUrl(href)) return null;
      return (async () => {
        try {
          link.setAttribute('href', await ctx.readDataUri(joinPath(baseDir, stripQuery(href))));
        } catch (error) {
          ctx.skip(error);
          link.removeAttribute('href');
        }
      })();
    });

    // Inline `style="…url(…)…"` attributes (e.g. hero background images).
    await inBatches(doc.querySelectorAll<HTMLElement>(INLINE_STYLE_SELECTOR), (el) => {
      const inlineStyle = el.getAttribute('style');
      if (!inlineStyle) return null;
      return (async () => {
        el.setAttribute('style', await inlineCss(ctx, inlineStyle, baseDir, 0));
      })();
    });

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
