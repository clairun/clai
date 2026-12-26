// @vitest-environment node
import { afterEach, expect, it, vi } from 'vitest';
import { getDocument } from 'pdfjs-dist/legacy/build/pdf.mjs';
import workerText from 'pdfjs-dist/legacy/build/pdf.worker.min.mjs?raw';
import { openPdf } from './pdfDocument';

// One page showing a 4 by 4 pixel image. pdf.js rebuilds the missing
// cross-reference table.
const stream = (dictionary: string, data: string) =>
  `<< ${dictionary} /Length ${data.length} >>\nstream\n${data}\nendstream`;
const pdfBytes = () => {
  const body = [
    '<< /Type /Catalog /Pages 2 0 R >>',
    '<< /Type /Pages /Kids [3 0 R] /Count 1 >>',
    '<< /Type /Page /Parent 2 0 R /MediaBox [0 0 9 9] /Contents 4 0 R /Resources << /XObject << /I 5 0 R >> >> >>',
    stream('', '9 0 0 9 0 0 cm /I Do'),
    stream('/Type /XObject /Subtype /Image /Width 4 /Height 4 /ColorSpace /DeviceRGB /BitsPerComponent 8', 'x'.repeat(48)),
  ].map((text, index) => `${index + 1} 0 obj\n${text}\nendobj\n`).join('');
  return new TextEncoder().encode(`%PDF-1.4\n${body}trailer << /Root 1 0 R /Size 6 >>\n`);
};

afterEach(() => {
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

it('the shipped pdf.js worker logs the sentence that openPdf looks for', () => {
  expect(workerText).toContain('Image exceeded maximum allowed size');
});

// Node has no Worker, so pdf.js loads the worker text that openPdf built into
// this thread, and openPdf refuses to go on.
it('the worker text reports an image over the limit only, and does nothing outside a worker', async () => {
  const warn = vi.spyOn(console, 'warn').mockImplementation(() => {});
  const postMessage = vi.fn();
  vi.stubGlobal('postMessage', postMessage);
  vi.stubGlobal('Worker', class {});
  vi.stubGlobal('Blob', class {
    constructor(readonly parts: string[]) {}
  });
  const createUrl = vi.spyOn(URL, 'createObjectURL').mockImplementation(
    (blob) => `data:text/javascript,${encodeURIComponent((blob as unknown as { parts: string[] }).parts.join(''))}`,
  );
  await expect(openPdf(pdfBytes(), { signal: new AbortController().signal, onMissingData() {} }))
    .rejects.toThrow('The PDF worker did not start');
  expect(globalThis).toHaveProperty('pdfjsWorker');
  expect(console.warn).toBe(warn);

  // The same text in a worker's scope; the fragment makes Node run it again.
  vi.stubGlobal('WorkerGlobalScope', class {});
  await import(/* @vite-ignore */ `${createUrl.mock.results[0]?.value}#worker`);
  const parse = async (maxImageSize: number) => {
    const task = getDocument({ data: pdfBytes(), maxImageSize, isOffscreenCanvasSupported: false });
    await (await (await task.promise).getPage(1)).getOperatorList();
    await task.destroy();
  };
  await parse(16);
  expect(postMessage).not.toHaveBeenCalled();
  await parse(15);
  expect(postMessage.mock.calls).toEqual([[{ claiPdf: 'image-left-out' }]]);
});
