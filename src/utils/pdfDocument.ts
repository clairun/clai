import type { PDFPageProxy } from 'pdfjs-dist';

/** Pages shown from one document; each costs a layout box and an observer. */
export const MAX_PDF_PAGES = 1_000;

/** Largest image drawn, in pixels: 268 MB decoded. pdf.js leaves out a larger one. */
const MAX_IMAGE_PIXELS = 64 * 1024 * 1024;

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
  });
  return libraryPromise;
};

/**
 * Opens an untrusted PDF. pdf.js gets the bytes and no URL, so it requests
 * nothing: the data files it can load on demand (character maps for CJK fonts
 * that aren't embedded, symbol fonts, JPEG 2000 and JBIG2 decoders) aren't
 * shipped, and `onMissingData` reports that the document needs one. Its
 * scripting module isn't shipped either, so document JavaScript never runs.
 *
 * Aborting `signal` ends the document's worker and frees its memory.
 */
export async function openPdf(
  bytes: Uint8Array,
  { signal, onMissingData }: { signal: AbortSignal; onMissingData: () => void },
): Promise<PdfDocument> {
  const { getDocument } = await loadLibrary();
  signal.throwIfAborted();
  const task = getDocument({
    data: bytes,
    maxImageSize: MAX_IMAGE_PIXELS,
    useWorkerFetch: false,
    BinaryDataFactory: class {
      fetch({ filename }: { filename: string }): Promise<never> {
        onMissingData();
        return Promise.reject(new Error(`${filename} is not shipped with CLAI`));
      }
    },
  });
  const destroy = () => void task.destroy();
  signal.addEventListener('abort', destroy, { once: true });
  try {
    const pdf = await task.promise;
    const shown = Math.min(pdf.numPages, MAX_PDF_PAGES);
    const pages = await Promise.all(
      Array.from({ length: shown }, (_, index) => pdf.getPage(index + 1).catch(() => null)),
    );
    return { pageCount: pdf.numPages, pages };
  } catch (error) {
    destroy();
    throw error;
  }
}

/** Why `openPdf` failed, for the user. */
export const pdfErrorMessage = (error: unknown): string =>
  error instanceof Error && error.name === 'PasswordException'
    ? 'This PDF is password-protected.'
    : 'This file is damaged or is not a PDF.';
