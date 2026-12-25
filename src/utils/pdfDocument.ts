import type { PDFDocumentLoadingTask, PDFPageProxy } from 'pdfjs-dist';

/** Pages shown from one document; each costs a layout box and an observer. */
export const MAX_PDF_PAGES = 1_000;

/**
 * Largest image decoded, in pixels; A4 at 600 dpi is 35 million. pdf.js leaves
 * a larger one out, blank, and doesn't report it.
 */
const MAX_IMAGE_PIXELS = 40_000_000;

/**
 * Decoded images a document may hold at once; an A4 scan at 600 dpi is 104 MB.
 * Decoding and drawing them takes several times more for a moment.
 */
const MAX_HELD_IMAGE_BYTES = 160_000_000;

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
      new Blob([worker.default], { type: 'text/javascript' }),
    );
    return library;
  }).catch((error: unknown) => {
    libraryPromise = null;
    throw error;
  });
  return libraryPromise;
};

const heldImageBytes = (pages: PdfDocument['pages']): number => {
  // Images used on several pages live in `commonObjs`, which all pages share.
  const stores = [pages.find(Boolean)?.commonObjs, ...pages.map((page) => page?.objs)];
  let bytes = 0;
  for (const store of stores) {
    for (const [, object] of store ?? []) bytes += object?.dataLen ?? 0;
  }
  return bytes;
};

/**
 * Opens an untrusted PDF. pdf.js gets the bytes and no URL, so it requests
 * nothing: the data files it can load on demand (character maps for CJK fonts
 * that aren't embedded, symbol fonts, JPEG 2000 and JBIG2 decoders) aren't
 * shipped, and `onMissingData` reports that the document needs one. Its
 * scripting module isn't shipped either, so document JavaScript never runs.
 * While it is open, pdf.js adds the document's fonts, and a hidden element for
 * its colour filters, to the app's page.
 *
 * Aborting `signal` ends the document's worker and frees its memory. So does
 * holding too many decoded images, which `onTooLarge` reports.
 */
export async function openPdf(
  bytes: Uint8Array,
  { signal, onMissingData, onTooLarge }: { signal: AbortSignal; onMissingData: () => void; onTooLarge: () => void },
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
    // The worker decodes a page's images without waiting for them to be drawn,
    // so only ending it keeps a page full of large ones from filling memory.
    port.addEventListener('message', () => {
      if (worker.destroyed || heldImageBytes(pages) <= MAX_HELD_IMAGE_BYTES) return;
      worker.destroy();
      onTooLarge();
    });
    return { pageCount: pdf.numPages, pages };
  } catch (error) {
    close();
    throw error;
  }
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
