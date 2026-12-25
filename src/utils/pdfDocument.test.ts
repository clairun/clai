import { beforeEach, describe, expect, it, vi } from 'vitest';
import { MAX_PDF_PAGES, openPdf, pdfErrorMessage } from './pdfDocument';

const getDocument = vi.hoisted(() => vi.fn());
vi.mock('pdfjs-dist/legacy/build/pdf.mjs', () => ({ getDocument, GlobalWorkerOptions: {} }));
vi.mock('pdfjs-dist/legacy/build/pdf.worker.min.mjs?raw', () => ({ default: '/* worker */' }));

const bytes = new Uint8Array([1]);
const documentOf = (numPages: number, getPage = async (n: number) => ({ n }) as unknown) => ({ numPages, getPage: vi.fn(getPage) });
const taskOf = (promise: Promise<unknown>) => ({ promise, destroy: vi.fn(async () => {}) });

describe('openPdf', () => {
  beforeEach(() => {
    URL.createObjectURL = vi.fn(() => 'blob:worker');
  });

  it('gives pdf.js no URL to request, and reports data files it asks for instead', async () => {
    getDocument.mockReturnValue(taskOf(Promise.resolve(documentOf(1))));
    const onMissingData = vi.fn();
    await openPdf(bytes, { signal: new AbortController().signal, onMissingData });

    const options = getDocument.mock.calls[0]?.[0];
    expect(Object.keys(options).filter((key) => /url$/i.test(key))).toEqual([]);
    expect(options.useWorkerFetch).toBe(false);
    expect(onMissingData).not.toHaveBeenCalled();
    await expect(new options.BinaryDataFactory({}).fetch({ filename: 'openjpeg.wasm' })).rejects.toThrow('openjpeg.wasm');
    expect(onMissingData).toHaveBeenCalledTimes(1);
  });

  it('opens at most MAX_PDF_PAGES pages, and keeps a place for one that is broken', async () => {
    const pdf = documentOf(MAX_PDF_PAGES + 5, async (n) => {
      if (n === 2) throw new Error('bad page');
      return { n };
    });
    getDocument.mockReturnValue(taskOf(Promise.resolve(pdf)));
    const { pageCount, pages } = await openPdf(bytes, { signal: new AbortController().signal, onMissingData: vi.fn() });

    expect(pageCount).toBe(MAX_PDF_PAGES + 5);
    expect(pages).toHaveLength(MAX_PDF_PAGES);
    expect(pages.slice(0, 3)).toEqual([{ n: 1 }, null, { n: 3 }]);
  });

  it('ends the worker when aborted, and when the file cannot be opened', async () => {
    const opened = taskOf(Promise.resolve(documentOf(1)));
    getDocument.mockReturnValue(opened);
    const controller = new AbortController();
    await openPdf(bytes, { signal: controller.signal, onMissingData: vi.fn() });
    expect(opened.destroy).not.toHaveBeenCalled();
    controller.abort();
    expect(opened.destroy).toHaveBeenCalled();

    const broken = taskOf(Promise.reject(new Error('Invalid PDF structure.')));
    getDocument.mockReturnValue(broken);
    await expect(openPdf(bytes, { signal: new AbortController().signal, onMissingData: vi.fn() })).rejects.toThrow('Invalid');
    expect(broken.destroy).toHaveBeenCalled();
  });
});

it('tells a password-protected file from a damaged one', () => {
  const named = (name: string) => Object.assign(new Error('x'), { name });
  expect(pdfErrorMessage(named('PasswordException'))).toMatch(/password-protected/);
  expect(pdfErrorMessage(named('InvalidPDFException'))).toMatch(/damaged or is not a PDF/);
});
