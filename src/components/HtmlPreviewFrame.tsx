import { useEffect, useState, type ReactNode } from 'react';
import { bundleHtmlForPreview, MAX_EMBEDDED_CHARS, type HtmlBundle } from '../utils/htmlBundle';
import styles from './WorkspaceFilePreviewPanel.module.css';

// postMessage `type` used by the HTML-preview iframe to ask the parent
// to open an external URL in the OS default browser. Keep in sync with
// `LINK_INTERCEPTOR_SOURCE` below.
export const EXTERNAL_LINK_MESSAGE_TYPE = 'clai-html-preview-open-external';

// postMessage `type` used when the iframe link points at another file in
// the same workspace (e.g. an index page linking to a report). The parent
// resolves the relative href against the current artifact's directory and
// opens the target as an artifact instead of navigating the iframe (which a
// sandboxed frame can't do) or leaking it to a browser tab.
export const INTERNAL_LINK_MESSAGE_TYPE = 'clai-html-preview-open-artifact';

// Script appended to the HTML preview document. Captures clicks on `<a>`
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
const LINK_INTERCEPTOR_SOURCE = `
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
})();
`;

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
      bodyScript: LINK_INTERCEPTOR_SOURCE,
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
  // `allow-scripts` lets the page and the link interceptor run. There is
  // deliberately no `allow-same-origin`: the frame keeps a unique origin, so
  // page JS can't reach the app's DOM or storage and can only postMessage,
  // which the panel filters by `type`.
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
      <iframe
        ref={frameRef}
        className={styles.htmlFrame}
        title={`${path} preview`}
        srcDoc={bundle.html}
        sandbox="allow-scripts"
        referrerPolicy="no-referrer"
      />
    </div>
  );
}
