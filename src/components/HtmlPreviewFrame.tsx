import { useCallback, useEffect, useRef, useState, type CSSProperties, type ReactNode } from 'react';
import { bundleHtmlForPreview, MAX_EMBEDDED_CHARS, type HtmlBundle } from '../utils/htmlBundle';
import { MAX_QUOTE_CHARS } from '../utils/quote';
import { dispatchQuote } from '../utils/workspaceUiEvents';
import { QuoteButton, quoteButtonPlace } from './QuoteSelectionButton';
import styles from './WorkspaceFilePreviewPanel.module.css';

// postMessage `type` used by the HTML-preview iframe to ask the parent
// to open an external URL in the OS default browser. Keep in sync with
// `PAGE_SCRIPT_SOURCE` below.
export const EXTERNAL_LINK_MESSAGE_TYPE = 'clai-html-preview-open-external';

// postMessage `type` used when the iframe link points at another file in
// the same workspace (e.g. an index page linking to a report). The parent
// resolves the relative href against the current artifact's directory and
// opens the target as an artifact instead of navigating the iframe (which a
// sandboxed frame can't do) or leaking it to a browser tab.
export const INTERNAL_LINK_MESSAGE_TYPE = 'clai-html-preview-open-artifact';

// postMessage `type` used to report the text selected in the page and where it
// ends, or, without a text, that there is nothing to quote any more.
export const SELECTION_MESSAGE_TYPE = 'clai-html-preview-selection';

// Script appended to the HTML preview document. Reports the text selected with
// the mouse, for the Quote button (see `QuotableFrame`). Captures clicks on `<a>`
// elements, suppresses the iframe's own (sandbox-broken) navigation, and
// posts the target up to the parent, which routes it one of two ways:
//   • external targets (http(s)/mailto/ftp/tel) → OS default browser;
//   • everything else relative (another file in the workspace) → opened as
//     an artifact in the preview panel.
// In-page anchors (`#section`) and `javascript:` URIs are left to the
// browser's native handling.
//
// The script needs `allow-scripts` in the iframe sandbox but deliberately
// runs WITHOUT `allow-same-origin`, so the iframe stays in a unique-origin
// sandbox — it can postMessage to the parent but cannot read the parent's
// DOM, cookies, or storage.
const PAGE_SCRIPT_SOURCE = `
(function () {
  var EXTERNAL_TYPE = ${JSON.stringify(EXTERNAL_LINK_MESSAGE_TYPE)};
  var INTERNAL_TYPE = ${JSON.stringify(INTERNAL_LINK_MESSAGE_TYPE)};
  var EXTERNAL_PROTOCOLS = ['http:', 'https:', 'mailto:', 'ftp:', 'tel:'];

  // Decide how a clicked anchor should be routed, based on the RAW href.
  // We must NOT resolve against document.baseURI: in an about:srcdoc frame
  // the spec resolves relative URLs against the *parent* document, so a
  // sibling link like "report.html" comes back as "http://localhost/report.html"
  // and would look external. The author's raw href is the real intent.
  // Returns null to let the browser handle it natively.
  function classify(anchor) {
    if (!anchor) return null;
    var raw = anchor.getAttribute('href');
    if (!raw) return null;
    raw = raw.trim();
    if (!raw || raw.charAt(0) === '#') return null; // empty or in-page anchor

    // Protocol-relative ("//host/…") is always external.
    if (raw.indexOf('//') === 0) {
      return { type: EXTERNAL_TYPE, url: anchor.href };
    }
    // An explicit URL scheme ("https:", "mailto:", "javascript:", …).
    var scheme = /^([a-z][a-z0-9+.-]*):/i.exec(raw);
    if (scheme) {
      var proto = scheme[1].toLowerCase() + ':';
      if (EXTERNAL_PROTOCOLS.indexOf(proto) !== -1) {
        return { type: EXTERNAL_TYPE, url: anchor.href };
      }
      // javascript:, data:, blob:, file:, unknown — leave to the browser.
      return null;
    }
    // No scheme and not protocol-relative → a relative (or root-absolute)
    // path inside the workspace. Send the RAW href so the parent can resolve
    // it against the current artifact's directory.
    return { type: INTERNAL_TYPE, href: raw };
  }

  function handler(event) {
    var target = event.target;
    if (!target || typeof target.closest !== 'function') return;
    var anchor = target.closest('a');
    var routed = classify(anchor);
    if (!routed) return;
    event.preventDefault();
    try {
      window.parent.postMessage(routed, '*');
    } catch (_) {
      // postMessage shouldn't throw, but the parent might be gone (e.g.
      // the panel was unmounted while the click was in flight). Nothing
      // useful we can do here.
    }
  }

  // Capture phase so we run before any in-document handlers, and so a
  // click on a descendant of <a> still hits us.
  document.addEventListener('click', handler, true);
  document.addEventListener('auxclick', handler, true);

  var SELECTION_TYPE = ${JSON.stringify(SELECTION_MESSAGE_TYPE)};

  var reported = false;

  function reportNothing() {
    reported = false;
    window.parent.postMessage({ type: SELECTION_TYPE }, '*');
  }

  function reportSelection() {
    var selection = window.getSelection();
    if (!selection.rangeCount || selection.isCollapsed) return;
    var rects = selection.getRangeAt(0).getClientRects();
    var end = rects[rects.length - 1];
    if (!end) return reportNothing();
    reported = true;
    window.parent.postMessage({
      type: SELECTION_TYPE,
      text: selection.toString(),
      top: end.top,
      bottom: end.bottom,
      right: end.right
    }, '*');
  }

  document.addEventListener('mouseup', function (event) {
    // Read in the next task, after the page's own handlers.
    if (event.button === 0) setTimeout(reportSelection);
  }, true);
  document.addEventListener('selectionchange', function () {
    if (window.getSelection().isCollapsed) reportNothing();
    else if (reported) reportSelection(); // extended, as with Shift+arrow
  });
  document.addEventListener('scroll', reportNothing, true);
  window.addEventListener('resize', reportNothing);
})();
`;

interface ReportedSelection {
  text: string;
  place: CSSProperties;
}

/** Checks a selection report. Any script in the page can post one, with any content. */
const readReport = (data: Record<string, unknown>, frame: HTMLIFrameElement): ReportedSelection | null => {
  const { text, top, bottom, right } = data;
  if (typeof text !== 'string') return null;
  if (![top, bottom, right].every(Number.isFinite)) return null;
  // Twice the limit: the quote drops blank space at both ends before it cuts to
  // the limit and says so. Half of a surrogate pair becomes U+FFFD: a message
  // holding one fails to send.
  const kept = text.slice(0, 2 * MAX_QUOTE_CHARS).replace(/\p{Surrogate}/gu, '\uFFFD');
  if (!kept.trim()) return null;
  const end = { top, bottom, right } as { top: number; bottom: number; right: number };
  const place = quoteButtonPlace(end, { width: frame.clientWidth, height: frame.clientHeight });
  // Absolute, so the box around the frame clips it; a fixed button would escape.
  return { text: kept, place: { ...place, position: 'absolute' } };
};

interface QuotableFrameProps {
  frameRef: (frame: HTMLIFrameElement | null) => void;
  path: string;
  html: string;
}

/**
 * The page in its sandbox, and the app's own Quote button for the selection the
 * page reports. Only a click on that button quotes. The report goes away with
 * the frame, since both live in this component.
 *
 * `allow-scripts` lets the page and `PAGE_SCRIPT_SOURCE` run. There is
 * deliberately no `allow-same-origin`: the frame keeps a unique origin, so page
 * JS can't reach the app's DOM or storage and can only postMessage, which its
 * receivers filter by `type`.
 */
function QuotableFrame({ frameRef, path, html }: QuotableFrameProps) {
  const [selected, setSelected] = useState<ReportedSelection | null>(null);
  const shownFrame = useRef<HTMLIFrameElement | null>(null);
  const setFrame = useCallback((frame: HTMLIFrameElement | null) => {
    shownFrame.current = frame;
    frameRef(frame);
  }, [frameRef]);

  useEffect(() => {
    const onMessage = (event: MessageEvent) => {
      const frame = shownFrame.current;
      if (!frame || event.source !== frame.contentWindow) return;
      const data = event.data as Record<string, unknown> | null;
      if (data?.type === SELECTION_MESSAGE_TYPE) setSelected(readReport(data, frame));
    };
    window.addEventListener('message', onMessage);
    return () => window.removeEventListener('message', onMessage);
  }, []);

  return (
    <div className={styles.htmlFrameArea}>
      <iframe
        ref={setFrame}
        className={styles.htmlFrame}
        title={`${path} preview`}
        srcDoc={html}
        sandbox="allow-scripts"
        referrerPolicy="no-referrer"
      />
      {selected && (
        <QuoteButton
          place={selected.place}
          onClick={() => {
            setSelected(null);
            dispatchQuote({ text: selected.text, source: path });
          }}
        />
      )}
    </div>
  );
}

interface HtmlPreviewFrameProps {
  frameRef: (frame: HTMLIFrameElement | null) => void;
  workspaceId: string;
  path: string;
  content: string;
  onOpenExternal: () => void;
  /** Shown instead of the frame when the page can't be previewed. */
  fallback: ReactNode;
}

interface BuiltBundle {
  workspaceId: string;
  path: string;
  content: string;
  includeMedia: boolean;
  result: HtmlBundle;
}

const MAX_LISTED_PATHS = 10;
const EMBED_LIMIT_MB = Math.round(MAX_EMBEDDED_CHARS / (1024 * 1024));

const plural = (count: number, one: string, many: string) => `${count} ${count === 1 ? one : many}`;

/**
 * Renders an HTML artifact in an isolated `srcDoc` iframe after inlining its
 * local files, with a short notice for anything the preview left out, or
 * `fallback` with the reason when it can't be previewed.
 */
export default function HtmlPreviewFrame({ frameRef, workspaceId, path, content, onOpenExternal, fallback }: HtmlPreviewFrameProps) {
  // Local `preload="none"` media stays out of the bundle until asked for.
  const [includeMedia, setIncludeMedia] = useState(false);
  const [built, setBuilt] = useState<BuiltBundle | null>(null);
  // Only a bundle built from exactly these inputs may render, so a slower
  // build for an earlier file or setting never shows.
  const bundle = built
    && built.workspaceId === workspaceId
    && built.path === path
    && built.content === content
    && built.includeMedia === includeMedia
    ? built.result
    : null;

  useEffect(() => {
    // Aborting stops queued reads and drops the result; a newer build (or
    // none, after unmount) owns the state.
    const controller = new AbortController();
    const done = (result: HtmlBundle) => {
      if (!controller.signal.aborted) setBuilt({ workspaceId, path, content, includeMedia, result });
    };
    bundleHtmlForPreview(workspaceId, path, content, {
      includeOnDemandMedia: includeMedia,
      signal: controller.signal,
      bodyScript: PAGE_SCRIPT_SOURCE,
    })
      .then(done)
      // The bundler rejects only on abort, when `done` ignores the result.
      .catch((error: unknown) => done({ status: 'unavailable', error: String(error) }));
    return () => controller.abort();
  }, [workspaceId, path, content, includeMedia]);

  if (!bundle) {
    return (
      <div className={styles.htmlBody}>
        <div className={styles.empty} role="status">
          {includeMedia ? 'Embedding media…' : 'Loading preview…'}
        </div>
      </div>
    );
  }

  if (bundle.status === 'unavailable') {
    // Laid out like the Source view, which scrolls in the panel body.
    return (
      <>
        <div className={styles.previewNotice} role="status">
          <p>{bundle.error} Its source is shown instead.</p>
          <div className={styles.previewNoticeActions}>
            <button type="button" className={styles.openExternalButton} onClick={() => onOpenExternal()}>
              Open with the system app
            </button>
          </div>
        </div>
        {fallback}
      </>
    );
  }

  const showMediaAction = !includeMedia && bundle.onDemandMediaCount > 0;
  const incomplete = bundle.omittedCount > 0 || bundle.failedPaths.length > 0;
  const listed = bundle.failedPaths.slice(0, MAX_LISTED_PATHS);
  return (
    <div className={styles.htmlBody}>
      {(showMediaAction || incomplete || bundle.mayImportLocalModules) && (
        <div className={styles.previewNotice}>
          {showMediaAction && (
            <p>
              Video and audio set to load on demand aren’t loaded yet
              ({plural(bundle.onDemandMediaCount, 'element', 'elements')}). Loading media reloads the page.
            </p>
          )}
          {bundle.omittedCount > 0 && (
            <p>
              {plural(bundle.omittedCount, 'reference was', 'references were')} left out to keep the preview
              under {EMBED_LIMIT_MB} MB.
            </p>
          )}
          {bundle.failedPaths.length > 0 && (
            <details>
              <summary>{plural(bundle.failedPaths.length, 'local file', 'local files')} couldn’t be loaded</summary>
              <ul>
                {listed.map((failed) => <li key={failed}>{failed}</li>)}
                {bundle.failedPaths.length > listed.length && (
                  <li>and {bundle.failedPaths.length - listed.length} more</li>
                )}
              </ul>
              <p>They may be missing, unreadable or larger than 10 MB.</p>
            </details>
          )}
          {bundle.mayImportLocalModules && (
            <p>
              This page’s JavaScript modules import other files, which the preview can’t load, so parts of
              the page may be missing.
            </p>
          )}
          {(showMediaAction || incomplete) && (
            <div className={styles.previewNoticeActions}>
              {showMediaAction && (
                <button type="button" className={styles.openExternalButton} onClick={() => setIncludeMedia(true)}>
                  Load media
                </button>
              )}
              {incomplete && (
                <button type="button" className={styles.openExternalButton} onClick={() => onOpenExternal()}>
                  Open with the system app
                </button>
              )}
            </div>
          )}
        </div>
      )}
      <QuotableFrame frameRef={frameRef} path={path} html={bundle.html} />
    </div>
  );
}
