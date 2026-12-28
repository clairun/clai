import { useEffect, useLayoutEffect, useRef, useState, type ComponentProps, type CSSProperties, type RefObject } from 'react';
import type { PDFPageProxy } from 'pdfjs-dist';
import { readWorkspaceFileBase64 } from '../workspace/client';
import { base64ToBytes } from '../utils/htmlBundle';
import { openPdf, pdfErrorMessage, renderPdfText, type PdfDocument } from '../utils/pdfDocument';
import styles from './WorkspaceFilePreviewPanel.module.css';

// 1 fits the page to the panel's width.
const ZOOM_LEVELS = [0.5, 0.75, 1, 1.25, 1.5, 2, 3, 4];
const FIT_WIDTH = ZOOM_LEVELS.indexOf(1);

// Limits for one page's canvas: 64 MB of pixels, and a side every webview
// accepts. A page zoomed past them is drawn at lower resolution and stretched.
const MAX_CANVAS_PIXELS = 16 * 1024 * 1024;
const MAX_CANVAS_SIDE = 16_384;

const canvasScale = (width: number, height: number, wanted: number): number =>
  Math.min(wanted, Math.sqrt(MAX_CANVAS_PIXELS / (width * height)), MAX_CANVAS_SIDE / Math.max(width, height));

/** Shows `canvas`, or nothing, in `host`; the one it replaces frees its pixels now. */
const showCanvas = (host: HTMLElement, canvas: HTMLCanvasElement | null) => {
  for (const old of host.querySelectorAll('canvas')) old.width = 0;
  host.replaceChildren(...(canvas ? [canvas] : []));
};

interface PdfPageProps {
  page: PDFPageProxy | null;
  label: string;
  /** CSS pixels. */
  width: number;
  scrollerRef: RefObject<HTMLElement | null>;
  /** Settles when the pages asked to draw have: they draw one at a time, to decode one page's images at a time. */
  queueRef: RefObject<Promise<void>>;
}

/** One page, holding a canvas and its text only while it is within a screen of the visible area. */
function PdfPage({ page, label, width, scrollerRef, queueRef }: PdfPageProps) {
  const hostRef = useRef<HTMLDivElement>(null);
  const textRef = useRef<HTMLDivElement>(null);
  const [near, setNear] = useState(false);
  const [failed, setFailed] = useState(!page);
  const size = page?.getViewport({ scale: 1 }) ?? { width: 1, height: 1 };

  useEffect(() => {
    const host = hostRef.current;
    if (!host) return undefined;
    const observer = new IntersectionObserver(
      (entries) => setNear(entries.at(-1)?.isIntersecting ?? false),
      { root: scrollerRef.current, rootMargin: '100% 0px' },
    );
    observer.observe(host);
    return () => observer.disconnect();
  }, [scrollerRef]);

  useEffect(() => {
    const host = hostRef.current;
    if (!host || !near) return undefined;
    return () => showCanvas(host, null);
  }, [near]);

  useEffect(() => {
    const host = hostRef.current;
    if (!host || !page || !near) return undefined;
    const base = page.getViewport({ scale: 1 });
    const wanted = (width / base.width) * window.devicePixelRatio;
    const viewport = page.getViewport({ scale: canvasScale(base.width, base.height, wanted) });
    let outdated = false;
    // Once started, a drawing finishes even if it is outdated: pdf.js goes on
    // decoding the images of a cancelled one, next to those of the next.
    const draw = async () => {
      if (outdated) return;
      const canvas = document.createElement('canvas');
      canvas.width = Math.max(1, Math.floor(viewport.width));
      canvas.height = Math.max(1, Math.floor(viewport.height));
      try {
        await page.render({ canvas, viewport }).promise;
        if (outdated) return;
        // The previous canvas stays, stretched, until this one is complete.
        showCanvas(host, canvas);
        setFailed(false);
      } catch {
        if (!outdated) setFailed(true);
      } finally {
        if (canvas.parentNode !== host) canvas.width = 0;
        // Asks pdf.js to free this page's images; ones that pages share may
        // stay cached.
        page.cleanup();
      }
    };
    queueRef.current = queueRef.current.then(draw);
    return () => {
      outdated = true;
    };
  }, [page, near, width, queueRef]);

  // Starts after the page's first drawing; no drawing waits for it. A new width
  // needs no new text: CSS scales it with the page.
  useEffect(() => {
    const host = textRef.current;
    if (!host || !page || !near) return undefined;
    const controller = new AbortController();
    const { signal } = controller;
    const addText = async () => {
      // Without its text the page is still shown, just not selectable.
      const text = await renderPdfText(page, signal).catch(() => null);
      if (text && !signal.aborted) host.replaceChildren(text);
    };
    void queueRef.current.then(addText);
    return () => {
      controller.abort();
      host.replaceChildren();
    };
  }, [page, near, queueRef]);

  // pdf.js's name for the CSS pixels per unit of the PDF.
  const scale = { '--total-scale-factor': (width / size.width) * (page?.userUnit ?? 1) } as CSSProperties;

  return (
    <div className={styles.pdfPage} style={{ ...scale, width, height: (width * size.height) / size.width }}>
      <div ref={hostRef} className={styles.pdfCanvas} role="img" aria-label={label} />
      <div ref={textRef} className={styles.pdfText} />
      {failed && <p className={styles.pdfPageError}>{label} can’t be shown.</p>}
    </div>
  );
}

/**
 * The middle of the visible area, in the scrolled content. The height includes
 * the horizontal scrollbar, which comes and goes as the panel changes width.
 */
const middleOf = ({ scrollLeft, scrollTop, clientWidth, offsetHeight }: HTMLElement) => ({
  x: scrollLeft + clientWidth / 2,
  y: scrollTop + offsetHeight / 2,
});

/** The pages at one zoom, in their own scroll area. */
function PdfPages({ pdf, zoom }: { pdf: PdfDocument; zoom: number }) {
  const scrollerRef = useRef<HTMLDivElement>(null);
  const [fitWidth, setFitWidth] = useState(0);
  const width = fitWidth * zoom;
  const shownWidth = useRef(0);
  const middle = useRef({ x: 0, y: 0 });
  const queueRef = useRef(Promise.resolve());

  useEffect(() => {
    const scroller = scrollerRef.current;
    if (!scroller) return undefined;
    const observer = new ResizeObserver(([entry]) => {
      if (entry) setFitWidth(Math.floor(entry.contentRect.width));
      // A new height moves the middle without a scroll event. A new width does
      // too, but the pages are about to follow it; until they do, a horizontal
      // scrollbar can show.
      middle.current.y = middleOf(scroller).y;
    });
    observer.observe(scroller);
    return () => observer.disconnect();
  }, []);

  // Keep the middle of the visible area in place when the pages change size.
  // It was noted before the change: by now the browser has limited the scroll
  // position to the new size.
  useLayoutEffect(() => {
    const scroller = scrollerRef.current;
    if (!scroller || !width) return;
    if (shownWidth.current) {
      const ratio = width / shownWidth.current;
      const { x, y } = middle.current;
      scroller.scrollLeft = x * ratio - scroller.clientWidth / 2;
      scroller.scrollTop = y * ratio - scroller.offsetHeight / 2;
    }
    shownWidth.current = width;
    middle.current = middleOf(scroller);
  }, [width]);

  return (
    // Focusable, so the keyboard can scroll it.
    <div
      ref={scrollerRef}
      className={styles.pdfScroller}
      role="region"
      aria-label="PDF pages"
      tabIndex={0}
      onScroll={(event) => {
        middle.current = middleOf(event.currentTarget);
      }}
    >
      {width > 0 && (
        // The gap scales with the pages, which keeps the scroll position exact.
        <div
          className={styles.pdfPages}
          style={{ gap: width * 0.02 }}
          // The browser keeps the selection when a part that can't be selected
          // is pressed.
          onMouseDown={({ button, target }) => {
            if (button === 0 && !(target instanceof HTMLSpanElement)) document.getSelection()?.removeAllRanges();
          }}
        >
          {pdf.pages.map((page, index) => (
            <PdfPage
              key={index}
              page={page}
              label={`Page ${index + 1} of ${pdf.pageCount}`}
              width={width}
              scrollerRef={scrollerRef}
              queueRef={queueRef}
            />
          ))}
        </div>
      )}
    </div>
  );
}

export type OpenInDefaultAppProps = Pick<ComponentProps<'button'>, 'onClick' | 'onKeyDown' | 'disabled'>;

interface PdfPreviewProps {
  workspaceId: string;
  path: string;
  /** Must refuse programs disguised as a PDF. Omit to hide the action. */
  openInDefaultAppProps?: OpenInDefaultAppProps;
}

type PdfState = { status: 'loading' } | { status: 'error'; message: string } | { status: 'ready'; pdf: PdfDocument };

/** Shows a workspace PDF. Mount it anew (`key`) to read the file again. */
export default function PdfPreview({ workspaceId, path, openInDefaultAppProps }: PdfPreviewProps) {
  const [state, setState] = useState<PdfState>({ status: 'loading' });
  const [missingData, setMissingData] = useState(false);
  const [zoomIndex, setZoomIndex] = useState(FIT_WIDTH);
  const zoom = ZOOM_LEVELS[zoomIndex] ?? 1;

  useEffect(() => {
    const controller = new AbortController();
    const { signal } = controller;
    const settle = (next: PdfState) => {
      if (!signal.aborted) setState(next);
    };
    const load = async () => {
      let base64: string;
      try {
        ({ base64 } = await readWorkspaceFileBase64(workspaceId, path));
      } catch (error) {
        // Tauri rejects with the command's error string, such as the size limit.
        settle({ status: 'error', message: error instanceof Error ? error.message : String(error) });
        return;
      }
      if (signal.aborted) return;
      try {
        const pdf = await openPdf(base64ToBytes(base64), {
          signal,
          onMissingData: () => {
            if (!signal.aborted) setMissingData(true);
          },
        });
        settle({ status: 'ready', pdf });
      } catch (error) {
        settle({ status: 'error', message: pdfErrorMessage(error) });
      }
    };
    void load();
    return () => controller.abort();
  }, [workspaceId, path]);

  const openButton = openInDefaultAppProps && (
    <button type="button" className={styles.openExternalButton} {...openInDefaultAppProps}>
      Open with the system app
    </button>
  );

  if (state.status === 'loading') {
    return <div className={styles.empty} role="status">Loading PDF…</div>;
  }
  if (state.status === 'error') {
    return (
      <div className={styles.error} role="alert">
        <div>This PDF can’t be shown here. {state.message}</div>
        {openButton}
      </div>
    );
  }

  const { pdf } = state;
  const hiddenPages = pdf.pageCount - pdf.pages.length;
  const percent = `${zoom * 100}%`;
  return (
    <div className={styles.htmlBody}>
      {(missingData || hiddenPages > 0) && (
        <div className={styles.previewNotice} role="status">
          {missingData && <p>Some text or images in this PDF use a format the preview can’t show.</p>}
          {hiddenPages > 0 && <p>Only the first {pdf.pages.length} of {pdf.pageCount} pages are shown.</p>}
          {openButton && <div className={styles.previewNoticeActions}>{openButton}</div>}
        </div>
      )}
      <div className={styles.pdfToolbar} role="group" aria-label="Zoom">
        <span>{pdf.pageCount} {pdf.pageCount === 1 ? 'page' : 'pages'}</span>
        <button
          type="button"
          className={styles.iconButton}
          onClick={() => setZoomIndex(zoomIndex - 1)}
          disabled={zoomIndex === 0}
          title="Zoom out"
          aria-label="Zoom out"
        >
          −
        </button>
        <button
          type="button"
          className={styles.viewSwitchButton}
          onClick={() => setZoomIndex(FIT_WIDTH)}
          title="Fit to width"
          aria-label={`${percent}, fit to width`}
        >
          {percent}
        </button>
        <button
          type="button"
          className={styles.iconButton}
          onClick={() => setZoomIndex(zoomIndex + 1)}
          disabled={zoomIndex === ZOOM_LEVELS.length - 1}
          title="Zoom in"
          aria-label="Zoom in"
        >
          +
        </button>
      </div>
      <div className={styles.quotable} data-quote-source={path}>
        <PdfPages pdf={pdf} zoom={zoom} />
      </div>
    </div>
  );
}
