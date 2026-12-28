import type { PDFDocumentLoadingTask, PDFPageProxy } from 'pdfjs-dist';

/** Pages shown from one document; each costs a layout box and an observer. */
export const MAX_PDF_PAGES = 1_000;

/**
 * Largest image decoded, in pixels; A4 at 600 dpi is 35 million. pdf.js leaves
 * out a larger one, which `onMissingData` reports.
 */
const MAX_IMAGE_PIXELS = 40_000_000;

/** Pieces of text in one page's text layer; each becomes one or two elements. */
export const MAX_TEXT_ITEMS = 5_000;

// Runs in the worker before pdf.js, which only logs that it left an image out.
// pdf.js ignores messages that aren't addressed to it. When the worker doesn't
// start, pdf.js runs this text on the app's own thread, where it must leave the
// console alone.
const REPORT_LEFT_OUT_IMAGES = `if (typeof WorkerGlobalScope !== 'undefined') {
  const { warn } = console;
  console.warn = (...args) => {
    warn(...args);
    if (String(args[0]).includes('Image exceeded maximum allowed size')) postMessage({ claiPdf: 'image-left-out' });
  };
}
`;

/** How long the worker of a closed document gets to finish before it is ended. */
const WORKER_GRACE_MS = 1_000;

export interface PdfDocument {
  pageCount: number;
  /** The first MAX_PDF_PAGES pages; null for one that can't be read. */
  pages: (PDFPageProxy | null)[];
}

type PdfLibrary = typeof import('pdfjs-dist');

let libraryPromise: Promise<PdfLibrary> | null = null;

// Evaluated on the first PDF only. The worker ships as text and starts from a
// blob URL, so nothing depends on the app's custom protocol serving modules.
const loadLibrary = (): Promise<PdfLibrary> => {
  libraryPromise ??= Promise.all([
    import('pdfjs-dist/legacy/build/pdf.mjs'),
    import('pdfjs-dist/legacy/build/pdf.worker.min.mjs?raw'),
  ]).then(([library, worker]) => {
    library.GlobalWorkerOptions.workerSrc = URL.createObjectURL(
      new Blob([REPORT_LEFT_OUT_IMAGES, worker.default], { type: 'text/javascript' }),
    );
    return library;
  }).catch((error: unknown) => {
    libraryPromise = null;
    throw error;
  });
  return libraryPromise;
};

/**
 * Opens an untrusted PDF. pdf.js gets the bytes and no URL, so it requests
 * nothing: the data files it can load on demand (character maps that some CJK
 * fonts need, embedded or not, symbol fonts, the JPEG 2000 decoder, and the
 * JBIG2 one, which also decodes CCITT fax images) aren't shipped.
 * `onMissingData` reports that the document needs one, or has an image over
 * MAX_IMAGE_PIXELS; it can be called several times. The scripting module isn't
 * shipped either, so document JavaScript never runs.
 * While it is open, pdf.js adds the document's fonts, and a hidden element for
 * its colour filters, to the app's page.
 *
 * The memory a document takes has no limit: one with many huge images can
 * exhaust it.
 *
 * Aborting `signal` ends the document's worker. If it has to be killed, those
 * fonts and that element stay in the app's page.
 */
export async function openPdf(
  bytes: Uint8Array,
  { signal, onMissingData }: { signal: AbortSignal; onMissingData: () => void },
): Promise<PdfDocument> {
  const { PDFWorker, getDocument } = await loadLibrary();
  signal.throwIfAborted();
  const worker = new PDFWorker();
  let task: PDFDocumentLoadingTask | undefined;
  // pdf.js asks the worker to finish, then removes the document's fonts and
  // filters from the app's page. A worker busy with a slow page never answers.
  const close = () => {
    const grace = new Promise((resolve) => setTimeout(resolve, WORKER_GRACE_MS));
    void Promise.race([task?.destroy(), grace])
      .catch(() => {})
      .finally(() => worker.destroy());
  };
  signal.addEventListener('abort', close, { once: true });
  try {
    await worker.promise;
    signal.throwIfAborted();
    // Without a worker pdf.js parses on the app's own thread, where a slow
    // file freezes the window.
    const { port } = worker;
    if (!(port instanceof Worker)) throw new Error('The PDF worker did not start');
    port.addEventListener('message', ({ data }: MessageEvent) => {
      if (data?.claiPdf === 'image-left-out') onMissingData();
    });
    task = getDocument({
      data: bytes,
      worker,
      maxImageSize: MAX_IMAGE_PIXELS,
      // With OffscreenCanvas, pdf.js looks for the engine's largest canvas by
      // allocating ever larger ones: gigabytes, for one image over 2048 px.
      isOffscreenCanvasSupported: false,
      useWorkerFetch: false,
      BinaryDataFactory: class {
        fetch({ filename }: { filename: string }): Promise<never> {
          onMissingData();
          return Promise.reject(new Error(`${filename} is not shipped with CLAI`));
        }
      },
    });
    const pdf = await task.promise;
    const shown = Math.min(pdf.numPages, MAX_PDF_PAGES);
    const pages = await Promise.all(
      Array.from({ length: shown }, (_, index) => pdf.getPage(index + 1).catch(() => null)),
    );
    return { pageCount: pdf.numPages, pages };
  } catch (error) {
    close();
    throw error;
  }
}

/**
 * The page's text as transparent spans, to lay over the drawn page. Rejects
 * for a page with more than MAX_TEXT_ITEMS pieces of text.
 * The strings are untrusted: pdf.js sets them as text, and takes only position,
 * size, font family, direction and language from the document. To measure text
 * it adds a hidden canvas, with that language, to the app's page, and removes it
 * with the document.
 *
 * Abort `signal` when the text is no longer wanted: pdf.js holds an unfinished
 * layer for as long as the app runs, even if the document's worker is gone.
 */
export async function renderPdfText(page: PDFPageProxy, signal: AbortSignal): Promise<HTMLElement> {
  const { TextLayer } = await loadLibrary();
  signal.throwIfAborted();
  let items = 0;
  // A stream, not getTextContent(): TextLayer wraps an object in a stream of its
  // own that refers back to the layer, and WebKit never frees such a cycle.
  const textContentSource = page.streamTextContent().pipeThrough(new TransformStream({
    transform(chunk, controller) {
      items += chunk.items.length;
      if (items > MAX_TEXT_ITEMS) throw new Error('Too much text for a text layer');
      // Copying ends at a NUL, which some fonts map a glyph to.
      for (const item of chunk.items) item.str = item.str?.replaceAll('\0', '');
      controller.enqueue(chunk);
    },
  }));
  const container = document.createElement('div');
  const layer = new TextLayer({ textContentSource, container, viewport: page.getViewport({ scale: 1 }) });
  signal.addEventListener('abort', () => layer.cancel(), { once: true });
  await layer.render();
  // Nothing else separates a page's last text from the next page's in a selection.
  container.append(document.createElement('br'));
  return container;
}

/** Why `openPdf` failed, for the user. */
export const pdfErrorMessage = (error: unknown): string => {
  switch (error instanceof Error && error.name) {
    case 'PasswordException':
      return 'This PDF is password-protected.';
    case 'InvalidPDFException':
      return 'This file is damaged or is not a PDF.';
    default:
      return 'The PDF viewer didn’t start or couldn’t read it.';
  }
};
