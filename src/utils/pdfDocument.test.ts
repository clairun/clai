import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { MAX_PDF_PAGES, openPdf, pdfErrorMessage } from './pdfDocument';

const { getDocument, workers, start } = vi.hoisted(() => ({
  getDocument: vi.fn(),
  workers: [] as { port: EventTarget; destroyed: boolean }[],
  start: { promise: Promise.resolve(), port: () => new EventTarget() },
}));
vi.mock('pdfjs-dist/legacy/build/pdf.mjs', () => ({
  getDocument,
  GlobalWorkerOptions: {},
  PDFWorker: class {
    port = start.port();
    promise = start.promise;
    destroyed = false;
    constructor() {
      workers.push(this);
    }
    destroy() {
      this.destroyed = true;
    }
  },
}));
vi.mock('pdfjs-dist/legacy/build/pdf.worker.min.mjs?raw', () => ({ default: '/* worker */' }));

class FakeWorker extends EventTarget {}

const bytes = new Uint8Array([1]);
const documentOf = (numPages: number, getPage = async (n: number) => ({ n }) as unknown) => ({ numPages, getPage: vi.fn(getPage) });
const taskOf = (promise: Promise<unknown>, destroy = async () => {}) => ({ promise, destroy: vi.fn(destroy) });
const never = () => new Promise<never>(() => {});
const optionsOf = (signal = new AbortController().signal) => ({ signal, onMissingData: vi.fn(), onTooLarge: vi.fn() });

beforeEach(() => {
  workers.length = 0;
  start.promise = Promise.resolve();
  start.port = () => new FakeWorker();
  vi.stubGlobal('Worker', FakeWorker);
  URL.createObjectURL = vi.fn(() => 'blob:worker');
  getDocument.mockReset();
});
afterEach(() => {
  vi.unstubAllGlobals();
  vi.useRealTimers();
});

describe('openPdf', () => {
  it('gives pdf.js no URL to request, and reports data files it asks for instead', async () => {
    getDocument.mockReturnValue(taskOf(Promise.resolve(documentOf(1))));
    const { onMissingData, ...rest } = optionsOf();
    await openPdf(bytes, { onMissingData, ...rest });

    const options = getDocument.mock.calls[0]?.[0];
    expect(Object.keys(options).filter((key) => /url$/i.test(key))).toEqual([]);
    expect(options.useWorkerFetch).toBe(false);
    expect(onMissingData).not.toHaveBeenCalled();
    await expect(new options.BinaryDataFactory({}).fetch({ filename: 'openjpeg.wasm' })).rejects.toThrow('openjpeg.wasm');
    expect(onMissingData).toHaveBeenCalledTimes(1);
  });

  it('limits the images pdf.js decodes, and stops it probing for the largest canvas', async () => {
    getDocument.mockReturnValue(taskOf(Promise.resolve(documentOf(1))));
    await openPdf(bytes, optionsOf());

    expect(getDocument.mock.calls[0]?.[0]).toMatchObject({
      worker: workers[0], maxImageSize: 40_000_000, isOffscreenCanvasSupported: false,
    });
  });

  it('opens at most MAX_PDF_PAGES pages, and keeps a place for one that is broken', async () => {
    const pdf = documentOf(MAX_PDF_PAGES + 5, async (n) => {
      if (n === 2) throw new Error('bad page');
      return { n };
    });
    getDocument.mockReturnValue(taskOf(Promise.resolve(pdf)));
    const { pageCount, pages } = await openPdf(bytes, optionsOf());

    expect(pageCount).toBe(MAX_PDF_PAGES + 5);
    expect(pages).toHaveLength(MAX_PDF_PAGES);
    expect(pages.slice(0, 3)).toEqual([{ n: 1 }, null, { n: 3 }]);
  });

  it('ends the worker once pdf.js has cleaned up, when aborted and when the file cannot be opened', async () => {
    let cleanedUp = () => {};
    const opened = taskOf(Promise.resolve(documentOf(1)), () => new Promise((resolve) => { cleanedUp = resolve; }));
    getDocument.mockReturnValue(opened);
    const controller = new AbortController();
    await openPdf(bytes, optionsOf(controller.signal));
    expect(opened.destroy).not.toHaveBeenCalled();
    controller.abort();
    expect(opened.destroy).toHaveBeenCalled();
    expect(workers[0]?.destroyed).toBe(false);
    cleanedUp();
    await vi.waitFor(() => expect(workers[0]?.destroyed).toBe(true));

    const broken = taskOf(Promise.reject(new Error('Invalid PDF structure.')));
    getDocument.mockReturnValue(broken);
    await expect(openPdf(bytes, optionsOf())).rejects.toThrow('Invalid');
    expect(broken.destroy).toHaveBeenCalled();
    await vi.waitFor(() => expect(workers[1]?.destroyed).toBe(true));
  });

  // A worker in a slow loop answers nothing, so neither promise settles.
  it.each([
    ['open', () => Promise.resolve(documentOf(1))],
    ['still opening', never],
  ])('ends a busy worker one second after a document that is %s is closed', async (_, opening) => {
    vi.useFakeTimers();
    getDocument.mockReturnValue(taskOf(opening(), never));
    const controller = new AbortController();
    void openPdf(bytes, optionsOf(controller.signal));
    await vi.advanceTimersByTimeAsync(0);
    expect(getDocument).toHaveBeenCalled();
    controller.abort();
    await vi.advanceTimersByTimeAsync(900);
    expect(workers[0]?.destroyed).toBe(false);
    await vi.advanceTimersByTimeAsync(200);
    expect(workers[0]?.destroyed).toBe(true);
  });

  it('ends the document when it holds too many decoded images, counting shared ones once', async () => {
    const commonObjs = [['shared', { dataLen: 50_000_000 }], ['font', {}]];
    const objs: [string, unknown][][] = [[], []];
    const pdf = documentOf(2, async (n) => ({ commonObjs, objs: objs[n - 1] }));
    getDocument.mockReturnValue(taskOf(Promise.resolve(pdf)));
    const options = optionsOf();
    await openPdf(bytes, options);
    const [worker] = workers;

    objs[0]?.push(['a', { dataLen: 60_000_000 }]);
    objs[1]?.push(['b', { dataLen: 50_000_000 }], ['pattern', null]);
    worker?.port.dispatchEvent(new Event('message'));
    expect(worker?.destroyed).toBe(false);

    objs[1]?.push(['c', { dataLen: 1 }]);
    worker?.port.dispatchEvent(new Event('message'));
    worker?.port.dispatchEvent(new Event('message'));
    expect(worker?.destroyed).toBe(true);
    expect(options.onTooLarge).toHaveBeenCalledTimes(1);
  });

  it('refuses to parse on the app’s own thread when the worker does not start', async () => {
    start.port = () => new EventTarget();
    await expect(openPdf(bytes, optionsOf())).rejects.toThrow('worker did not start');
    expect(getDocument).not.toHaveBeenCalled();
    await vi.waitFor(() => expect(workers[0]?.destroyed).toBe(true));
  });

  it('loads pdf.js again after a load that failed', async () => {
    vi.resetModules();
    const fresh = await import('./pdfDocument');
    vi.mocked(URL.createObjectURL).mockImplementationOnce(() => { throw new Error('no memory'); });
    getDocument.mockReturnValue(taskOf(Promise.resolve(documentOf(1))));
    await expect(fresh.openPdf(bytes, optionsOf())).rejects.toThrow('no memory');
    await expect(fresh.openPdf(bytes, optionsOf())).resolves.toMatchObject({ pageCount: 1 });
  });
});

it('blames the file only when the file is at fault', () => {
  const named = (name: string) => Object.assign(new Error('x'), { name });
  expect(pdfErrorMessage(named('PasswordException'))).toMatch(/password-protected/);
  expect(pdfErrorMessage(named('InvalidPDFException'))).toMatch(/damaged or is not a PDF/);
  expect(pdfErrorMessage(new Error('Setting up fake worker failed'))).toMatch(/viewer didn’t start or couldn’t read it/);
});
