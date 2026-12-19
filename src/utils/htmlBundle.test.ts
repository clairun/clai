import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

// The bundler pulls every local resource through readWorkspaceFileBase64.
// Back it with an in-memory file table keyed by workspace-relative path so
// we can assert on path resolution, inlining, and graceful failure.
const mockRead = vi.hoisted(() => vi.fn());
vi.mock('../workspace/client', () => ({ readWorkspaceFileBase64: mockRead }));

import {
  bundleHtmlForPreview,
  isWorkspaceRelativeHref,
  MAX_ATTRIBUTE_CHARS,
  MAX_CONCURRENT_READS,
  MAX_ELEMENTS,
  MAX_EMBEDDED_CHARS,
  MAX_REFERENCES,
  resolveWorkspacePath,
} from './htmlBundle';

/** A bundle that must have been prepared; fails the test otherwise. */
const ready = async (...args: Parameters<typeof bundleHtmlForPreview>) => {
  const result = await bundleHtmlForPreview(...args);
  if (result.status !== 'ready') throw new Error(`expected a ready bundle: ${result.error}`);
  return result;
};

// Test fixtures are ASCII, so btoa is an adequate (and tsc-clean) base64.
const b64 = (text: string): string => btoa(text);

// path -> { mime, text } | { mime, base64 } for binaries
type Entry = { mime: string; text?: string; base64?: string };

const serve = (files: Record<string, Entry>, path: string) => {
  const entry = files[path];
  if (!entry) throw new Error(`File not found: ${path}`);
  return {
    path,
    mime: entry.mime,
    base64: entry.base64 ?? b64(entry.text ?? ''),
  };
};

const seedFiles = (files: Record<string, Entry>) => {
  mockRead.mockImplementation(async (_workspaceId: string, path: string) => serve(files, path));
};

/** Like seedFiles, but reads of `held` wait until the returned release runs. */
const seedFilesHolding = (held: string, files: Record<string, Entry>): (() => void) => {
  let release = () => {};
  const gate = new Promise<void>((resolve) => {
    release = resolve;
  });
  mockRead.mockImplementation(async (_workspaceId: string, path: string) => {
    if (path === held) await gate;
    return serve(files, path);
  });
  return release;
};

/** Paths read so far, in the order the reads started. */
const requested = () => mockRead.mock.calls.map((call) => String(call[1]));

/** Lets every queued callback run, so whatever can start has. */
const settle = async () => {
  for (let i = 0; i < 5; i += 1) await new Promise((resolve) => setTimeout(resolve, 0));
};

beforeEach(() => {
  mockRead.mockReset();
});

describe('bundleHtmlForPreview', () => {
  it('inlines a relative stylesheet into a <style> tag', async () => {
    seedFiles({
      'reports/assets/style.css': { mime: 'text/css', text: 'body { color: red; }' },
    });
    const html = '<html><head><link rel="stylesheet" href="assets/style.css"></head><body>hi</body></html>';

    const { html: out } = await ready('ws', 'reports/2026-05-31.html', html);

    expect(out).toContain('<style>body { color: red; }</style>');
    expect(out).not.toContain('<link');
    expect(mockRead).toHaveBeenCalledWith('ws', 'reports/assets/style.css');
  });

  it('resolves ../ references against the HTML file directory', async () => {
    seedFiles({
      'shared/base.css': { mime: 'text/css', text: '.x{}' },
    });
    const html = '<link rel="stylesheet" href="../shared/base.css">';

    await ready('ws', 'reports/page.html', html);

    expect(mockRead).toHaveBeenCalledWith('ws', 'shared/base.css');
  });

  it('inlines images referenced by relative src as data URIs', async () => {
    seedFiles({
      'reports/logo.png': { mime: 'image/png', base64: 'QUJD' }, // "ABC"
    });
    const html = '<img src="logo.png">';

    const { html: out } = await ready('ws', 'reports/page.html', html);

    expect(out).toContain('src="data:image/png;base64,QUJD"');
  });

  it('inlines url() and recursive @import inside CSS, relative to the CSS file', async () => {
    seedFiles({
      'reports/assets/main.css': {
        mime: 'text/css',
        text: '@import "theme.css"; .hero { background: url(img/bg.png); }',
      },
      'reports/assets/theme.css': { mime: 'text/css', text: 'body{margin:0}' },
      'reports/assets/img/bg.png': { mime: 'image/png', base64: 'QUJD' },
    });
    const html = '<link rel="stylesheet" href="assets/main.css">';

    const { html: out } = await ready('ws', 'reports/page.html', html);

    expect(out).toContain('body{margin:0}'); // @import inlined
    expect(out).toContain('url("data:image/png;base64,QUJD")'); // url() resolved under assets/img
    expect(mockRead).toHaveBeenCalledWith('ws', 'reports/assets/theme.css');
    expect(mockRead).toHaveBeenCalledWith('ws', 'reports/assets/img/bg.png');
  });

  it('inlines each supported @import and url() form in place', async () => {
    seedFiles({
      'reports/a.css': { mime: 'text/css', text: '.a{}' },
      'reports/b.css': { mime: 'text/css', text: '.b{}' },
      'reports/c.css': { mime: 'text/css', text: '.c{}' },
      'reports/d.css': { mime: 'text/css', text: '.d{}' },
      'reports/e.png': { mime: 'image/png', base64: 'QUJD' },
      'reports/f.png': { mime: 'image/png', base64: 'RkZG' },
    });
    const css = [
      '@import "a.css";',
      "@import 'b.css' screen;",
      '@IMPORT url(c.css);',
      '@import url( "d.css" ) print and (min-width: 1px);',
      '.e{background:url( e.png )}',
      ".f{background:url('f.png'),URL(\"e.png?v=1\")}",
      '.g{background:url(data:image/png;base64,AAAA)}',
      '.h{background:url("https://cdn.example.com/h.png")}',
    ].join('\n');

    const { html } = await ready('ws', 'reports/page.html', `<style>${css}</style>`);

    expect(parse(html).querySelector('style')!.textContent).toBe([
      '.a{}',
      '.b{}',
      '.c{}',
      '.d{}',
      '.e{background:url("data:image/png;base64,QUJD")}',
      '.f{background:url("data:image/png;base64,RkZG"),url("data:image/png;base64,QUJD")}',
      '.g{background:url(data:image/png;base64,AAAA)}',
      '.h{background:url("https://cdn.example.com/h.png")}',
    ].join('\n'));
  });

  it('embeds a quoted url() whose name holds spaces, parentheses or the other quote', async () => {
    seedFiles({
      "reports/shot (1).png": { mime: 'image/png', base64: 'QUJD' },
      "reports/it's.png": { mime: 'image/png', base64: 'RkZG' },
    });
    const html = `<style>.a{background:url('shot (1).png')}.b{background:url("it's.png")}</style>`;

    const { html: out } = await ready('ws', 'reports/page.html', html);

    expect(parse(out).querySelector('style')!.textContent)
      .toBe('.a{background:url("data:image/png;base64,QUJD")}.b{background:url("data:image/png;base64,RkZG")}');
  });

  it('treats only CSS whitespace as whitespace in url() and @import', async () => {
    seedFiles({
      'reports/a\u00a0b.png': { mime: 'image/png', base64: 'QUJD' },
      'reports/c.css': { mime: 'text/css', text: '.c{}' },
      'reports/d.png': { mime: 'image/png', base64: 'RkZG' },
    });
    // CSS whitespace is space, tab and line breaks only: the no-break space
    // belongs to the file name, ends no `@import` keyword, and a URL with
    // a real space before its end is invalid.
    const css = [
      '.a{background:url(a\u00a0b.png)}',
      '@import\u00a0"c.css";',
      '.d{background:url(d .png)}',
    ].join('\n');

    const { html } = await ready('ws', 'reports/page.html', `<style>${css}</style>`);

    expect(parse(html).querySelector('style')!.textContent).toBe([
      '.a{background:url("data:image/png;base64,QUJD")}',
      '@import\u00a0"c.css";',
      '.d{background:url(d .png)}',
    ].join('\n'));
    expect(requested()).toEqual(['reports/a\u00a0b.png']);
  });

  it('embeds url() in a style attribute whatever its case', async () => {
    seedFiles({ 'reports/a.png': { mime: 'image/png', base64: 'QUJD' } });
    const html = [
      '<div id="upper" style="background: URL(a.png)"></div>',
      '<div id="mixed" style="background: Url( \'a.png\' )"></div>',
      '<div id="bad" style="background: URL(a b.png)"></div>',
    ].join('');

    const result = await ready('ws', 'reports/page.html', html);

    const doc = parse(result.html);
    expect(doc.getElementById('upper')!.getAttribute('style')).toBe('background: url("data:image/png;base64,QUJD")');
    expect(doc.getElementById('mixed')!.getAttribute('style')).toBe('background: url("data:image/png;base64,QUJD")');
    // An invalid URL loads nothing, so it is left as written.
    expect(doc.getElementById('bad')!.getAttribute('style')).toBe('background: URL(a b.png)');
    expect(requested()).toEqual(['reports/a.png']);
  });

  it('leaves absolute and remote references untouched', async () => {
    seedFiles({});
    const html = [
      '<link rel="stylesheet" href="https://cdn.example.com/x.css">',
      '<img src="/root/abs.png">',
      '<img src="data:image/gif;base64,AA==">',
      '<a href="#section">jump</a>',
    ].join('');

    const { html: out } = await ready('ws', 'reports/page.html', html);

    expect(out).toContain('href="https://cdn.example.com/x.css"');
    expect(out).toContain('src="/root/abs.png"');
    expect(out).toContain('data:image/gif;base64,AA==');
    expect(mockRead).not.toHaveBeenCalled();
  });

  it('takes local references it could not read out of the page', async () => {
    // Left as written, each would resolve against the app's own address.
    seedFiles({
      'reports/ok.png': { mime: 'image/png', base64: 'QUJD' },
      'reports/main.css': { mime: 'text/css', text: '@import "gone-import.css"; .a { background: url(gone-bg.png); }' },
    });
    const html = [
      '<link rel="stylesheet" href="missing.css" id="sheet">',
      '<link rel="stylesheet" href="main.css">',
      '<link rel="icon" href="gone-icon.png" id="icon">',
      '<script defer src="gone.js" id="script">ignored text</script>',
      '<img src="gone.png" id="img" alt="x">',
      '<img srcset="gone-1x.png 1x, ok.png 2x" id="set">',
      '<video poster="gone-poster.png" id="video"><source src="gone.mp4" type="video/mp4"></video>',
      '<div style="background: url(gone-div.png)" id="div"></div>',
    ].join('');

    const result = await ready('ws', 'reports/page.html', html);

    const doc = parse(result.html);
    expect(result.html).not.toMatch(/gone|missing/);
    expect(doc.getElementById('sheet')!.hasAttribute('href')).toBe(false);
    expect(doc.getElementById('icon')!.hasAttribute('href')).toBe(false);
    const script = doc.getElementById('script')!;
    expect(script.hasAttribute('src')).toBe(false);
    expect(script.textContent).toBe('');
    expect(doc.getElementById('img')!.hasAttribute('src')).toBe(false);
    expect(doc.getElementById('img')!.getAttribute('alt')).toBe('x');
    expect(doc.getElementById('set')!.getAttribute('srcset')).toBe('data:image/png;base64,QUJD 2x');
    expect(doc.getElementById('video')!.hasAttribute('poster')).toBe(false);
    expect(doc.querySelector('#video source')).toBeNull();
    expect(doc.querySelector('style')!.textContent).toBe(' .a { background: url("data:,"); }');
    expect(doc.getElementById('div')!.getAttribute('style')).toBe('background: url("data:,")');
    expect(result.failedPaths).toHaveLength(10);
    expect(result.omittedCount).toBe(0);
  });

  it('reports the local files it could not read', async () => {
    seedFiles({});
    const html = '<link rel="stylesheet" href="missing.css"><img src="gone.png"><img src="gone.png">';

    const result = await ready('ws', 'reports/page.html', html);

    expect([...result.failedPaths].sort()).toEqual(['reports/gone.png', 'reports/missing.css']);
    expect(result.omittedCount).toBe(0);
  });

  it('strips ?query / #fragment when resolving but inlines the asset', async () => {
    seedFiles({
      'reports/assets/font.woff2': { mime: 'font/woff2', base64: 'QUJD' },
    });
    const html = '<style>@font-face{src:url(assets/font.woff2?v=2)}</style>';

    const { html: out } = await ready('ws', 'reports/page.html', html);

    expect(out).toContain('url("data:font/woff2;base64,QUJD")');
    expect(mockRead).toHaveBeenCalledWith('ws', 'reports/assets/font.woff2');
  });

  it('reads each distinct path once even when referenced repeatedly', async () => {
    seedFiles({
      'reports/a.png': { mime: 'image/png', base64: 'QUJD' },
    });
    const html = '<img src="a.png"><img src="a.png"><img src="a.png">';

    await ready('ws', 'reports/page.html', html);

    const readsOfA = mockRead.mock.calls.filter((c) => c[1] === 'reports/a.png');
    expect(readsOfA).toHaveLength(1);
  });
});

// The bundled document parsed back, as the iframe will see it.
const parse = (html: string) => new DOMParser().parseFromString(html, 'text/html');
const decodeDataUri = (uri: string | null) => atob((uri ?? '').slice((uri ?? '').indexOf(',') + 1));

describe('bundleHtmlForPreview scripts', () => {
  it('keeps external script attributes so deferred and module scripts run in authored order', async () => {
    seedFiles({
      'reports/app.js': { mime: 'text/javascript', text: 'document.querySelector("h1").textContent = "after";' },
      'reports/mod.js': { mime: 'text/javascript', text: 'export const x = 1;' },
    });
    const html = [
      '<html><head>',
      '<script defer src="app.js" id="deferred" data-x="1"></script>',
      '<script async type="module" src="mod.js" integrity="sha384-abc" crossorigin="anonymous"></script>',
      '</head><body><h1>before</h1></body></html>',
    ].join('');

    const { html: out } = await ready('ws', 'reports/page.html', html);

    const doc = parse(out);
    const deferred = doc.getElementById('deferred')!;
    expect(deferred.hasAttribute('defer')).toBe(true);
    expect(deferred.getAttribute('data-x')).toBe('1');
    expect(deferred.parentElement?.localName).toBe('head');
    expect(deferred.getAttribute('src')).toMatch(/^data:text\/javascript;charset=utf-8;base64,/);
    expect(decodeDataUri(deferred.getAttribute('src'))).toContain('"after"');
    expect(deferred.textContent).toBe('');

    const mod = doc.querySelector('script[type="module"]')!;
    expect(mod.hasAttribute('async')).toBe(true);
    expect(mod.getAttribute('integrity')).toBe('sha384-abc');
    expect(mod.getAttribute('crossorigin')).toBe('anonymous');
    expect(mod.getAttribute('src')).toMatch(/^data:text\/javascript;charset=utf-8;base64,/);
  });

  it('gives each module URL its own opaque data: URL, so identical files at two paths both run', async () => {
    const same = 'globalThis.runs = (globalThis.runs ?? 0) + 1;';
    seedFiles({
      'reports/a.js': { mime: 'text/javascript', text: same },
      'reports/lib/b.js': { mime: 'text/javascript', text: same },
    });
    const html = [
      '<script type="module" src="a.js" id="a"></script>',
      '<script type="module" src="lib/b.js" id="b"></script>',
      '<script type="module" src="./lib/../a.js" id="alias"></script>',
      '<script type="module" src="a.js?v=2" id="query"></script>',
      '<script type="module" src="a.js#x" id="hash"></script>',
      '<script src="a.js" id="classic"></script>',
    ].join('');

    const { html: out } = await ready('ws', 'reports/page.html', html);

    const doc = parse(out);
    const src = (id: string) => doc.getElementById(id)!.getAttribute('src')!;
    const code = `data:text/javascript;charset=utf-8;base64,${b64(same)}`;
    expect(src('a')).toBe(`${code}#m1`);
    expect(src('b')).toBe(`${code}#m2`);
    // The same URL, written another way, is the same module and runs once.
    expect(src('alias')).toBe(src('a'));
    // A query or fragment makes another module, as it does for the browser.
    expect(src('query')).toBe(`${code}#m3`);
    expect(src('hash')).toBe(`${code}#m4`);
    // Classic scripts run once per element whatever their URL.
    expect(src('classic')).toBe(code);
    expect(out).not.toContain('a.js');
    expect([...requested()].sort()).toEqual(['reports/a.js', 'reports/lib/b.js']);
  });

  it('identifies modules by browser URL, whatever file each reads', async () => {
    const same = 'globalThis.runs = (globalThis.runs ?? 0) + 1;';
    seedFiles({
      'reports/a.js': { mime: 'text/javascript', text: same },
      'reports/lib/a.js': { mime: 'text/javascript', text: same },
    });
    const html = [
      '<script type="module" src="a.js?q=é" id="raw"></script>',
      '<script type="module" src="a.js?q=%C3%A9" id="encoded"></script>',
      '<script type="module" src="lib/a.js" id="single"></script>',
      '<script type="module" src="lib//a.js" id="double"></script>',
      '<script type="module" src="../reports/lib/a.js" id="climb"></script>',
    ].join('');

    const { html: out } = await ready('ws', 'reports/page.html', html);

    const doc = parse(out);
    const src = (id: string) => doc.getElementById(id)!.getAttribute('src')!;
    const code = `data:text/javascript;charset=utf-8;base64,${b64(same)}`;
    // The browser escapes é in a query, so both spell one URL: it runs once.
    expect(src('raw')).toBe(`${code}#m1`);
    expect(src('encoded')).toBe(src('raw'));
    // An empty path segment makes another URL, so it runs again, though
    // both read the same file.
    expect(src('single')).toBe(`${code}#m2`);
    expect(src('double')).toBe(`${code}#m3`);
    expect(src('climb')).toBe(src('single'));
    expect([...requested()].sort()).toEqual(['reports/a.js', 'reports/lib/a.js']);
  });

  it('identifies modules on a page whose first path name holds a colon', async () => {
    seedFiles({ 'a:b/x.js': { mime: 'text/javascript', text: 'x' } });
    const html = '<script type="module" src="x.js" id="a"></script><script type="module" src="./x.js" id="b"></script>';

    const { html: out } = await ready('ws', 'a:b/page.html', html);

    const doc = parse(out);
    expect(doc.getElementById('a')!.getAttribute('src')).toBe(`data:text/javascript;charset=utf-8;base64,${b64('x')}#m1`);
    expect(doc.getElementById('b')!.getAttribute('src')).toBe(doc.getElementById('a')!.getAttribute('src'));
  });

  it('keeps a script containing a closing script tag inside its element', async () => {
    seedFiles({
      'reports/tricky.js': { mime: 'text/javascript', text: 'var s = "</script><h2 id=leak>leaked</h2>";' },
    });
    const html = '<body><script src="tricky.js"></script><p id="after">after</p></body>';

    const { html: out } = await ready('ws', 'reports/page.html', html);

    const doc = parse(out);
    expect(doc.getElementById('leak')).toBeNull();
    expect(doc.querySelectorAll('script')).toHaveLength(1);
    expect(doc.getElementById('after')).not.toBeNull();
  });

  it('appends the body script as the last element of body, whatever the page text says', async () => {
    seedFiles({});
    const html = '<body><script>var t = "</body>";</script><p>x</p></body><!-- </body> -->';

    const { html: out } = await ready('ws', 'reports/page.html', html, { bodyScript: 'window.marker = 1;' });

    const doc = parse(out);
    const last = doc.body.lastElementChild!;
    expect(last.localName).toBe('script');
    expect(last.textContent).toBe('window.marker = 1;');
    expect(doc.querySelectorAll('script')).toHaveLength(2);
    expect(doc.querySelector('script')!.textContent).toBe('var t = "</body>";');
  });

  it('flags module scripts that import local files, and only those', async () => {
    seedFiles({
      'reports/main.js': { mime: 'text/javascript', text: "import { dep } from './dep.js';\ndep();" },
      'reports/plain.js': { mime: 'text/javascript', text: 'export const important = 1;' },
      'reports/classic.js': { mime: 'text/javascript', text: "/* import x from './x.js' */" },
    });

    const external = await ready('ws', 'reports/page.html', '<script type="module" src="main.js"></script>');
    const inline = await ready('ws', 'reports/page.html', '<script type="module">import("../lib/x.js")</script>');
    const none = await ready(
      'ws',
      'reports/page.html',
      '<script type="module" src="plain.js"></script><script src="classic.js"></script>'
        + '<script type="module">import { a } from "https://cdn.example.com/a.js";</script>',
    );

    expect(external.mayImportLocalModules).toBe(true);
    expect(inline.mayImportLocalModules).toBe(true);
    expect(none.mayImportLocalModules).toBe(false);
  });

  // 60,000 whitespace characters: overlapping repetitions around the
  // optional parenthesis would take billions of steps to reject this.
  const whitespace = ' \t\n'.repeat(20_000);

  it('rejects a long whitespace run that leads to no local import in linear time', async () => {
    const code = `import${whitespace}{ a } from${whitespace}x;`;
    seedFiles({ 'reports/spaced.js': { mime: 'text/javascript', text: code } });

    const started = performance.now();
    const inline = await ready('ws', 'reports/page.html', `<script type="module">${code}</script>`);
    const external = await ready('ws', 'reports/page.html', '<script type="module" src="spaced.js"></script>');
    const elapsed = performance.now() - started;

    expect(inline.mayImportLocalModules).toBe(false);
    expect(external.mayImportLocalModules).toBe(false);
    expect(elapsed).toBeLessThan(1000);
  });

  it('flags a local import whatever whitespace surrounds the parenthesis', async () => {
    const dynamic = await ready(
      'ws',
      'reports/page.html',
      `<script type="module">import${whitespace}(${whitespace}'./x.js')</script>`,
    );
    const fromClause = await ready(
      'ws',
      'reports/page.html',
      `<script type="module">import { a } from${whitespace}"../lib/a.js";</script>`,
    );

    expect(dynamic.mayImportLocalModules).toBe(true);
    expect(fromClause.mayImportLocalModules).toBe(true);
  });
});

describe('bundleHtmlForPreview on-demand media', () => {
  const page = [
    '<video id="hero" preload="none" poster="poster.png" controls>',
    '<source src="clip.webm" type="video/webm"><source src="clip.mp4" type="video/mp4">',
    '<source src="https://cdn.example.com/clip.ogv">',
    '</video>',
    '<audio id="song" src="song.mp3" preload="auto"></audio>',
    '<video id="auto" src="loop.mp4" preload="none" autoplay muted></video>',
  ].join('');
  const files = {
    'reports/poster.png': { mime: 'image/png', base64: 'UE5H' },
    'reports/clip.webm': { mime: 'video/webm', base64: 'V0VCTQ==' },
    'reports/clip.mp4': { mime: 'video/mp4', base64: 'TVA0' },
    'reports/song.mp3': { mime: 'audio/mpeg', base64: 'TVAz' },
    'reports/loop.mp4': { mime: 'video/mp4', base64: 'TE9PUA==' },
  };

  it('defers local preload="none" sources but keeps the poster and ordinary media', async () => {
    seedFiles(files);

    const result = await ready('ws', 'reports/page.html', page);

    const doc = parse(result.html);
    // Deferred <source> elements go entirely: one left without `src` fires an
    // error event. The remote one goes too, or playing would fetch it first.
    expect(doc.querySelectorAll('#hero source')).toHaveLength(0);
    expect(result.html).not.toContain('cdn.example.com');
    expect(doc.getElementById('hero')!.getAttribute('poster')).toBe('data:image/png;base64,UE5H');
    expect(doc.getElementById('song')!.getAttribute('src')).toBe('data:audio/mpeg;base64,TVAz');
    expect(doc.getElementById('auto')!.getAttribute('src')).toBe('data:video/mp4;base64,TE9PUA==');
    expect(result.onDemandMediaCount).toBe(1);
    const readPaths = mockRead.mock.calls.map((c) => c[1]);
    expect(readPaths).not.toContain('reports/clip.webm');
    expect(readPaths).not.toContain('reports/clip.mp4');
  });

  it('embeds the deferred sources when asked to', async () => {
    seedFiles(files);

    const result = await ready('ws', 'reports/page.html', page, { includeOnDemandMedia: true });

    const sources = [...parse(result.html).querySelectorAll('#hero source')];
    expect(sources.map((s) => s.getAttribute('src'))).toEqual([
      'data:video/webm;base64,V0VCTQ==',
      'data:video/mp4;base64,TVA0',
      'https://cdn.example.com/clip.ogv',
    ]);
    expect(result.onDemandMediaCount).toBe(0);
  });

  // Playing a list whose local sources were deferred would fetch a remote
  // fallback, so the whole list waits.
  const fallback = 'http://127.0.0.1:8800/fallback.mp4';
  const mixedLists = [
    `<link rel="preload" as="video" href="${fallback}" id="hint">`,
    '<video id="list" preload="none" controls>',
    `<source src="clip.webm" type="video/webm"><source src="${fallback}" type="video/mp4">`,
    '</video>',
    `<audio id="attr" preload="none" src="song.mp3"><source src="${fallback}"></audio>`,
    `<video id="remote" preload="none"><source src="https://cdn.example.com/only.mp4"></video>`,
  ].join('');

  it('defers a mixed source list whole, leaving no remote source or hint to fetch', async () => {
    seedFiles(files);

    const result = await ready('ws', 'reports/page.html', mixedLists);

    const doc = parse(result.html);
    expect(doc.querySelectorAll('#list source, #attr source')).toHaveLength(0);
    expect(doc.getElementById('attr')!.hasAttribute('src')).toBe(false);
    expect(doc.getElementById('hint')!.getAttribute('rel')).toBe('');
    // A list with no local source is left as written.
    expect(doc.querySelector('#remote source')!.getAttribute('src')).toBe('https://cdn.example.com/only.mp4');
    expect(result.onDemandMediaCount).toBe(2);
    expect(mockRead).not.toHaveBeenCalled();
  });

  it('restores a mixed source list in authored order, local first, when asked to', async () => {
    seedFiles(files);

    const result = await ready('ws', 'reports/page.html', mixedLists, { includeOnDemandMedia: true });

    const doc = parse(result.html);
    expect([...doc.querySelectorAll('#list source')].map((s) => s.getAttribute('src'))).toEqual([
      'data:video/webm;base64,V0VCTQ==',
      fallback,
    ]);
    expect(doc.getElementById('attr')!.getAttribute('src')).toBe('data:audio/mpeg;base64,TVAz');
    expect(doc.querySelector('#attr source')!.getAttribute('src')).toBe(fallback);
    expect(doc.getElementById('hint')!.getAttribute('href')).toBe(fallback);
    expect(result.onDemandMediaCount).toBe(0);
  });

  // Which hints the frame would resolve to a deferred source isn't
  // predicted: while any media waits, every fetch hint does.
  const hints = [
    '<link id="local" rel="preload" as="video" href="clip.mp4">',
    '<link id="responsive" rel="preload" as="image" imagesrcset="//cdn.example/a.png 1x, b.png 2x" imagesizes="50vw">',
    '<link id="module" rel="modulepreload" href="https://cdn.example/m.js">',
    '<link id="prefetch" rel="Prefetch" href="https://other.example/next.html">',
    '<link id="style" rel=" PreLoad  stylesheet " as="style" href="style.css">',
    '<link id="icon" rel="icon" href="poster.png">',
  ].join('');
  const withStyle = { ...files, 'reports/style.css': { mime: 'text/css', text: '.s{color:red}' } };
  const rels = (html: string) => {
    const doc = parse(html);
    return ['local', 'responsive', 'module', 'prefetch'].map((id) => doc.getElementById(id)!.getAttribute('rel'));
  };

  it('pauses every preload, modulepreload and prefetch hint while media waits, keeping other roles', async () => {
    seedFiles(withStyle);

    const result = await ready('ws', 'reports/page.html', hints + page);

    const doc = parse(result.html);
    expect(rels(result.html)).toEqual(['', '', '', '']);
    expect(doc.getElementById('local')!.getAttribute('href')).toBe('clip.mp4');
    expect(['imagesrcset', 'imagesizes'].filter((name) => doc.getElementById('responsive')!.hasAttribute(name))).toEqual([]);
    expect(doc.querySelector('style')!.textContent).toBe('.s{color:red}');
    expect(doc.getElementById('icon')!.getAttribute('href')).toBe('data:image/png;base64,UE5H');
    expect(new Set(requested())).toEqual(new Set(['reports/style.css', 'reports/poster.png', 'reports/song.mp3', 'reports/loop.mp4']));
  });

  it('restores every hint as written on Load media', async () => {
    seedFiles(withStyle);

    const result = await ready('ws', 'reports/page.html', hints + page, { includeOnDemandMedia: true });

    const doc = parse(result.html);
    expect(rels(result.html)).toEqual(['preload', 'preload', 'modulepreload', 'Prefetch']);
    expect(doc.getElementById('local')!.getAttribute('href')).toBe('data:video/mp4;base64,TVA0');
    expect(doc.getElementById('responsive')!.getAttribute('imagesrcset')).toBe('//cdn.example/a.png 1x, b.png 2x');
  });

  it('leaves every hint as written when no media waits', async () => {
    seedFiles(withStyle);

    const result = await ready('ws', 'reports/page.html', `${hints}<video preload="none" src="https://cdn.example/only.mp4"></video>`);

    expect(rels(result.html)).toEqual(['preload', 'preload', 'modulepreload', 'Prefetch']);
    expect(parse(result.html).getElementById('responsive')!.getAttribute('imagesizes')).toBe('50vw');
    expect(result.onDemandMediaCount).toBe(0);
  });
});

describe('bundleHtmlForPreview limits', () => {
  it('counts every embedding of a repeated file and leaves the rest as written past the limit', async () => {
    // Each data URI is just over a third of the budget, so two fit.
    const base64 = 'A'.repeat(Math.floor(MAX_EMBEDDED_CHARS / 3));
    seedFiles({ 'reports/big.png': { mime: 'image/png', base64 } });
    const html = '<img id="a" src="big.png"><img id="b" src="big.png"><img id="c" src="big.png">';

    const result = await ready('ws', 'reports/page.html', html);

    // Counted in the string: parsing ~22 MB back would only slow the test.
    expect(result.html.split('src="data:image/png;base64,').length - 1).toBe(2);
    expect(result.html).not.toContain('big.png');
    expect(result.html).toMatch(/<img id="[abc]">/);
    expect(result.omittedCount).toBe(1);
    expect(mockRead).toHaveBeenCalledTimes(1);
  });

  it('stops reading many large files once the budget is spent', async () => {
    // One shared string: the test holds a single copy however many reads
    // return it. Three fit the budget; the rest must not all be read.
    const base64 = 'A'.repeat(10 * 1024 * 1024);
    const started: string[] = [];
    mockRead.mockImplementation(async (_ws: string, path: string) => {
      started.push(path);
      await new Promise((resolve) => setTimeout(resolve, 1));
      return { path, mime: 'image/png', base64 };
    });
    const count = 40;
    const html = Array.from({ length: count }, (_, i) => `<img src="img${i}.png"><img src="img${i}.png">`).join('');

    const result = await ready('ws', 'reports/page.html', html);

    const fitting = Math.floor(MAX_EMBEDDED_CHARS / base64.length);
    expect(started.length).toBeLessThanOrEqual(fitting + MAX_CONCURRENT_READS);
    expect(new Set(started).size).toBe(started.length);
    const embedded = result.html.split('src="data:image/png;base64,').length - 1;
    expect(embedded).toBeGreaterThan(0);
    expect(embedded).toBeLessThanOrEqual(fitting);
    expect(result.omittedCount).toBe(2 * count - embedded);
    expect(result.html.length).toBeLessThan(MAX_EMBEDDED_CHARS + html.length);
    expect(result.html).not.toMatch(/img\d+\.png/);
    expect(result.failedPaths).toEqual([]);
  });

  it('decodes a text file that does not fit once, however often it is referenced', async () => {
    // 20 MiB of base64 fits the budget; its 15 MiB of decoded text doesn't fit beside it.
    const bytes = 15 * 1024 * 1024;
    seedFiles({ 'reports/huge.css': { mime: 'text/css', base64: 'YWFh'.repeat(bytes / 3) } });
    const html = '<link rel="stylesheet" href="huge.css">'.repeat(3) + '<p>body</p>';
    // jsdom decodes small inputs of its own (URL hosts), so count only
    // decodes of this file's bytes.
    const decode = vi.spyOn(TextDecoder.prototype, 'decode');
    let decodesOfFile = 0;
    let result: Awaited<ReturnType<typeof ready>>;
    try {
      result = await ready('ws', 'reports/page.html', html);
    } finally {
      // Read before restoring, which also clears the recorded calls.
      decodesOfFile = decode.mock.calls
        .filter(([input]) => ArrayBuffer.isView(input) && input.byteLength === bytes).length;
      decode.mockRestore();
    }

    expect(decodesOfFile).toBe(1);
    expect(mockRead).toHaveBeenCalledTimes(1);
    expect(result.omittedCount).toBe(3);
    expect(result.html).not.toContain('huge.css');
    expect(parse(result.html).querySelector('p')?.textContent).toBe('body');
  });

  it('keeps at most MAX_CONCURRENT_READS reads in flight', async () => {
    let active = 0;
    let peak = 0;
    mockRead.mockImplementation(async (_ws: string, path: string) => {
      active += 1;
      peak = Math.max(peak, active);
      await new Promise((resolve) => setTimeout(resolve, 1));
      active -= 1;
      return { path, mime: 'image/png', base64: 'QUJD' };
    });
    const html = Array.from({ length: 12 }, (_, i) => `<img src="img${i}.png">`).join('');

    const result = await ready('ws', 'reports/page.html', html);

    expect(mockRead).toHaveBeenCalledTimes(12);
    expect(peak).toBe(MAX_CONCURRENT_READS);
    expect(result.html.match(/data:image\/png/g)).toHaveLength(12);
  });

  it('starts no further reads once cancelled and rejects with AbortError', async () => {
    const controller = new AbortController();
    const releases: (() => void)[] = [];
    mockRead.mockImplementation((_ws: string, path: string) => new Promise((resolve) => {
      releases.push(() => resolve({ path, mime: 'image/png', base64: 'QUJD' }));
    }));
    const html = Array.from({ length: 10 }, (_, i) => `<img src="img${i}.png">`).join('');

    const pending = bundleHtmlForPreview('ws', 'reports/page.html', html, { signal: controller.signal });
    await vi.waitFor(() => expect(mockRead).toHaveBeenCalledTimes(MAX_CONCURRENT_READS));
    controller.abort();
    releases.forEach((release) => release());

    await expect(pending).rejects.toHaveProperty('name', 'AbortError');
    expect(mockRead).toHaveBeenCalledTimes(MAX_CONCURRENT_READS);
  });
});

describe('bundleHtmlForPreview pending reference operations', () => {
  const png = { mime: 'image/png', base64: 'QUJD' };
  // 40 references to the held file: two blocks of them pass the limit.
  const held = '.h{background:url(held.png)}'.repeat(40);

  it('shares the limit between a stylesheet and the one it imports', async () => {
    const release = seedFilesHolding('reports/held.png', {
      'reports/held.png': png,
      'reports/inner.png': png,
      'reports/outer.png': png,
      'reports/a.css': { mime: 'text/css', text: `${held}.i{background:url(inner.png)}` },
    });
    const html = `<style>${held}@import "a.css";.o{background:url(outer.png)}</style>`;

    const pending = ready('ws', 'reports/page.html', html);
    await vi.waitFor(() => expect(requested()).toContain('reports/a.css'));
    await settle();

    // 40 + 24 held url()s fill the limit: nothing after them starts.
    expect([...requested()].sort()).toEqual(['reports/a.css', 'reports/held.png']);
    release();
    const result = await pending;
    expect(result.html.split('data:image/png;base64,QUJD').length - 1).toBe(82);
    expect(result.html).not.toContain('@import');
  });

  it('inlines sibling imports one after the other', async () => {
    const release = seedFilesHolding('reports/held.png', {
      'reports/held.png': png,
      'reports/b.png': png,
      'reports/a.css': { mime: 'text/css', text: '.a{background:url(held.png)}' },
      'reports/b.css': { mime: 'text/css', text: '.b{background:url(b.png)}' },
    });

    const pending = ready('ws', 'reports/page.html', '<style>@import "a.css";@import "b.css";</style>');
    await vi.waitFor(() => expect(requested()).toContain('reports/held.png'));
    await settle();

    expect(requested()).toEqual(['reports/a.css', 'reports/held.png']);
    release();
    const result = await pending;
    expect(parse(result.html).querySelector('style')!.textContent)
      .toBe('.a{background:url("data:image/png;base64,QUJD")}.b{background:url("data:image/png;base64,QUJD")}');
  });

  it('holds at most the limit of srcset elements, each read in order', async () => {
    const files: Record<string, Entry> = { 'reports/held.png': png, 'reports/last.png': png };
    for (let i = 0; i < 64; i += 1) files[`reports/x${i}.png`] = png;
    const release = seedFilesHolding('reports/held.png', files);
    const html = Array.from({ length: 64 }, (_, i) => `<img srcset="held.png 1x, x${i}.png 2x">`).join('')
      + '<img id="last" srcset="last.png">';

    const pending = ready('ws', 'reports/page.html', html);
    await vi.waitFor(() => expect(requested()).toContain('reports/held.png'));
    await settle();

    // Each element waits on its first candidate; the 65th waits for a slot.
    expect(requested()).toEqual(['reports/held.png']);
    release();
    const result = await pending;
    expect(mockRead).toHaveBeenCalledTimes(66);
    expect(parse(result.html).getElementById('last')!.getAttribute('srcset')).toBe('data:image/png;base64,QUJD');
  });
});

describe('bundleHtmlForPreview reference budget', () => {
  it('stops at the reference budget in CSS and reads nothing more', async () => {
    seedFiles({ 'reports/a.png': { mime: 'image/png', base64: 'QUJD' } });
    const html = `<style>${'.x{background:url(a.png)}'.repeat(MAX_REFERENCES + 1)}</style>`;

    const result = await bundleHtmlForPreview('ws', 'reports/page.html', html);

    expect(result).toEqual({ status: 'unavailable', error: expect.stringContaining('too many to preview') });
    expect(mockRead).toHaveBeenCalledTimes(1);
  });

  it('stops an @import fan-out at the reference budget', async () => {
    // Ten self-imports per level would be 10^8 imports by the depth limit.
    seedFiles({ 'reports/fan.css': { mime: 'text/css', text: '@import "fan.css";'.repeat(10) } });

    const result = await bundleHtmlForPreview('ws', 'reports/page.html', '<link rel="stylesheet" href="fan.css">');

    expect(result.status).toBe('unavailable');
    expect(mockRead).toHaveBeenCalledTimes(1);
  });

  it('stops a huge srcset at the reference budget', async () => {
    seedFiles({ 'reports/a.png': { mime: 'image/png', base64: 'QUJD' } });
    const html = `<img srcset="${'a.png 1x, '.repeat(MAX_REFERENCES + 1)}">`;

    const result = await bundleHtmlForPreview('ws', 'reports/page.html', html);

    expect(result.status).toBe('unavailable');
    expect(mockRead).toHaveBeenCalledTimes(1);
  });

  it('previews a page just under the budget', async () => {
    seedFiles({ 'reports/a.png': { mime: 'image/png', base64: 'QUJD' } });
    // One reference is the <style> element itself.
    const html = `<style>${'.x{background:url(a.png)}'.repeat(MAX_REFERENCES - 1)}</style>`;

    const result = await ready('ws', 'reports/page.html', html);

    expect(result.html.split('data:image/png;base64,QUJD').length - 1).toBe(MAX_REFERENCES - 1);
  });

  it('keeps the comma inside a data: URL in srcset', async () => {
    seedFiles({ 'reports/b.png': { mime: 'image/png', base64: 'QkJC' } });
    const html = '<img srcset="data:image/png;base64,AAAA 1x, b.png 2x,c.png">';

    const result = await ready('ws', 'reports/page.html', html);

    expect(parse(result.html).querySelector('img')!.getAttribute('srcset'))
      .toBe('data:image/png;base64,AAAA 1x, data:image/png;base64,QkJC 2x');
    expect(result.failedPaths).toEqual(['reports/c.png']);
  });
});

describe('bundleHtmlForPreview reference budget with deferred media', () => {
  const files = {
    'reports/a.png': { mime: 'image/png', base64: 'QUJD' },
    'reports/clip.mp4': { mime: 'video/mp4', base64: 'TVA0' },
    'reports/song.mp3': { mime: 'audio/mpeg', base64: 'TVAz' },
  };
  const modes = [
    { mode: 'deferred', includeOnDemandMedia: false },
    { mode: 'embedded', includeOnDemandMedia: true },
  ];
  // A <video> with neither a local src nor a poster is no reference itself.
  const sourcesOnly = (count: number) => `<video preload="none" controls>${'<source src="clip.mp4">'.repeat(count)}</video>`;
  // Five references besides the <source> children.
  const mixed = (count: number) => [
    '<link rel="preload" as="video" href="clip.mp4">', // 1, loses its href when deferred
    '<style>.x{background:url(a.png)}</style>', // 2: the element and its url()
    '<video preload="none" poster="a.png" src="clip.mp4">', // 1: src and poster count once
    '<source src="clip.mp4">'.repeat(count),
    '</video>',
    '<audio preload="none" src="song.mp3"></audio>', // 1, loses its src when deferred
  ].join('');
  // Five references in inline CSS besides the <source> children.
  const inline = (count: number) => [
    '<div style="background:url(a.png)"></div>', // 2: the element and its url()
    `<style>${'.x{background:url(a.png)}'.repeat(2)}</style>`, // 3
    sourcesOnly(count),
  ].join('');

  it.each(modes)('previews $mode sources exactly at the budget', async ({ includeOnDemandMedia }) => {
    seedFiles(files);

    const result = await ready('ws', 'reports/page.html', sourcesOnly(MAX_REFERENCES), { includeOnDemandMedia });

    expect(result.onDemandMediaCount).toBe(includeOnDemandMedia ? 0 : 1);
    expect(mockRead).toHaveBeenCalledTimes(includeOnDemandMedia ? 1 : 0);
  });

  it.each(modes)('shows no preview for one $mode source past the budget', async ({ includeOnDemandMedia }) => {
    seedFiles(files);

    const result = await bundleHtmlForPreview('ws', 'reports/page.html', sourcesOnly(MAX_REFERENCES + 1), { includeOnDemandMedia });

    expect(result).toEqual({ status: 'unavailable', error: expect.stringContaining('too many to preview') });
    if (!includeOnDemandMedia) expect(mockRead).not.toHaveBeenCalled();
  });

  it.each(modes)('counts $mode media, hints and CSS together at the budget', async ({ includeOnDemandMedia }) => {
    seedFiles(files);

    const atLimit = await bundleHtmlForPreview('ws', 'reports/page.html', mixed(MAX_REFERENCES - 5), { includeOnDemandMedia });
    const pastLimit = await bundleHtmlForPreview('ws', 'reports/page.html', mixed(MAX_REFERENCES - 4), { includeOnDemandMedia });

    expect(atLimit).toMatchObject({ status: 'ready', onDemandMediaCount: includeOnDemandMedia ? 0 : 2 });
    expect(pastLimit.status).toBe('unavailable');
  });

  it('counts deferred sources with inline CSS references at the budget', async () => {
    seedFiles(files);

    const atLimit = await bundleHtmlForPreview('ws', 'reports/page.html', inline(MAX_REFERENCES - 5));
    const pastLimit = await bundleHtmlForPreview('ws', 'reports/page.html', inline(MAX_REFERENCES - 4));

    expect(atLimit).toMatchObject({ status: 'ready', onDemandMediaCount: 1 });
    expect(pastLimit.status).toBe('unavailable');
  });

  // Distinct files, so nothing deferred or read is shared between elements.
  const posters = (count: number) => Array.from(
    { length: count },
    (_, i) => `<video preload=none poster=a.png src=${i}.mp4></video>`,
  ).join('');

  it.each(modes)('counts each $mode video with a poster and a src once at the budget', async ({ includeOnDemandMedia }) => {
    seedFiles(files);

    const result = await ready('ws', 'reports/page.html', posters(MAX_REFERENCES), { includeOnDemandMedia });

    expect(result.onDemandMediaCount).toBe(includeOnDemandMedia ? 0 : MAX_REFERENCES);
  });

  it.each(modes)('rejects one $mode video with a poster past the budget before any read', async ({ includeOnDemandMedia }) => {
    seedFiles(files);

    const result = await bundleHtmlForPreview('ws', 'reports/page.html', posters(MAX_REFERENCES + 1), { includeOnDemandMedia });

    expect(result).toEqual({ status: 'unavailable', error: expect.stringContaining('too many to preview') });
    expect(mockRead).not.toHaveBeenCalled();
  });

  // One reference for the hint besides the <source> children.
  const hinted = (count: number) => `<link rel="preload prefetch" as="video" href="clip.mp4">${sourcesOnly(count)}`;

  it.each(modes)('counts a $mode preload hint with several rel tokens at the budget', async ({ includeOnDemandMedia }) => {
    seedFiles(files);

    const atLimit = await bundleHtmlForPreview('ws', 'reports/page.html', hinted(MAX_REFERENCES - 1), { includeOnDemandMedia });
    const pastLimit = await bundleHtmlForPreview('ws', 'reports/page.html', hinted(MAX_REFERENCES), { includeOnDemandMedia });

    expect(atLimit.status).toBe('ready');
    expect(pastLimit.status).toBe('unavailable');
  });
});

describe('bundleHtmlForPreview element budget', () => {
  const modes = [
    { mode: 'deferred', includeOnDemandMedia: false },
    { mode: 'embedded', includeOnDemandMedia: true },
  ];
  const image = { 'reports/a.png': { mime: 'image/png', base64: 'QUJD' } };
  // Parsing these takes seconds in jsdom.
  const timeout = 60_000;
  // Apparent opening tags the parser never makes elements: inside a comment.
  // The <img> is the one more.
  const apparent = (count: number) => `<img src="a.png"><!--${'<a'.repeat(count - 1)}-->`;
  // Elements without as many apparent tags: the parser adds <html>, <head>
  // and <body>, three elements besides the <img> and the paragraphs.
  const parsed = (count: number) => `<img src="a.png">${'<p>'.repeat(count - 4)}`;

  it.each(modes)('previews $mode text with exactly the most apparent tags', async ({ includeOnDemandMedia }) => {
    seedFiles(image);

    const result = await ready('ws', 'reports/page.html', apparent(MAX_ELEMENTS), { includeOnDemandMedia });

    expect(result.html).toContain('data:image/png;base64,QUJD');
  }, timeout);

  it.each(modes)('shows no preview for one $mode apparent tag too many, before parsing or reading', async ({ includeOnDemandMedia }) => {
    seedFiles(image);
    const parseSpy = vi.spyOn(DOMParser.prototype, 'parseFromString');

    try {
      const result = await bundleHtmlForPreview('ws', 'reports/page.html', apparent(MAX_ELEMENTS + 1), { includeOnDemandMedia });

      expect(result).toEqual({ status: 'unavailable', error: expect.stringContaining('elements, too many to preview') });
      expect(parseSpy).not.toHaveBeenCalled();
      expect(mockRead).not.toHaveBeenCalled();
    } finally {
      parseSpy.mockRestore();
    }
  }, timeout);

  it('counts < followed by an ASCII letter only', async () => {
    // Closing tags, bogus comments and `<` before a digit, a space or a
    // non-ASCII letter open no element.
    const others = '</a><!x><?x><1<  <\u00e9'.repeat(Math.ceil(MAX_ELEMENTS / 6));

    const result = await ready('ws', 'reports/page.html', `<p>${others}`);

    expect(result.html).toContain('<p>');
  }, timeout);

  it.each(modes)('previews a $mode page with exactly the most parsed elements', async ({ includeOnDemandMedia }) => {
    seedFiles(image);

    const result = await ready('ws', 'reports/page.html', parsed(MAX_ELEMENTS), { includeOnDemandMedia });

    expect(result.html).toContain('data:image/png;base64,QUJD');
  }, timeout);

  it.each(modes)('shows no preview for one $mode parser-added element too many, before reading', async ({ includeOnDemandMedia }) => {
    seedFiles(image);

    const result = await bundleHtmlForPreview('ws', 'reports/page.html', parsed(MAX_ELEMENTS + 1), { includeOnDemandMedia });

    expect(result).toEqual({ status: 'unavailable', error: expect.stringContaining('elements, too many to preview') });
    expect(mockRead).not.toHaveBeenCalled();
  }, timeout);

  // In a template, after a start tag, each `</br>` is parsed as a <br>:
  // elements without apparent opening tags, in content that isn't among
  // the template's children. The <img> inside is inert and never read.
  const templates = [
    {
      shape: 'a template',
      // <html>, <head>, <template>, <body> and b.png, plus <div> and a.png in the content.
      page: (count: number) => `<template><div><img src="a.png">${'</br>'.repeat(count - 7)}</template><img src="b.png">`,
    },
    {
      shape: 'nested templates',
      // One more: the inner <template>.
      page: (count: number) => `<template><template><div><img src="a.png">${'</br>'.repeat(count - 8)}</template></template><img src="b.png">`,
    },
  ];
  const withTemplates = templates.flatMap((t) => modes.map((m) => ({ ...t, ...m })));
  const images = { ...image, 'reports/b.png': { mime: 'image/png', base64: 'QkJC' } };

  // Counted here with querySelectorAll, independently of the bundler's walk.
  const allElements = (root: ParentNode): number => [...root.querySelectorAll('*')]
    .reduce((sum, el) => sum + 1 + (el instanceof HTMLTemplateElement ? allElements(el.content) : 0), 0);

  it.each(templates)('builds $shape with as many elements as it claims', ({ page }) => {
    expect(allElements(parse(page(MAX_ELEMENTS)))).toBe(MAX_ELEMENTS);
  }, timeout);

  it.each(withTemplates)('previews $shape, $mode, with exactly the most elements', async ({ page, includeOnDemandMedia }) => {
    seedFiles(images);

    const result = await ready('ws', 'reports/page.html', page(MAX_ELEMENTS), { includeOnDemandMedia });

    expect(requested()).toEqual(['reports/b.png']);
    expect(result.html).toContain('<img src="a.png">');
  }, timeout);

  it.each(withTemplates)('shows no preview for $shape, $mode, one element too many, before reading', async ({ page, includeOnDemandMedia }) => {
    seedFiles(images);

    const result = await bundleHtmlForPreview('ws', 'reports/page.html', page(MAX_ELEMENTS + 1), { includeOnDemandMedia });

    expect(result).toEqual({ status: 'unavailable', error: expect.stringContaining('elements, too many to preview') });
    expect(mockRead).not.toHaveBeenCalled();
  }, timeout);
});

describe('bundleHtmlForPreview attribute budget', () => {
  const modes = [
    { mode: 'deferred', includeOnDemandMedia: false },
    { mode: 'embedded', includeOnDemandMedia: true },
  ];
  const image = { 'reports/b.png': { mime: 'image/png', base64: 'QkJC' } };
  // Parsing and serializing tens of MB takes seconds in jsdom.
  const timeout = 60_000;
  const tooMuch = 'attributes hold more than';

  // The parser copies an open <b>, attributes and all, into each later
  // paragraph: 128 elements from one written <b> and 127 `<p>x`.
  const copies = 128;
  const value = 262_000;
  const formatted = `<p><b data-x="${'a'.repeat(value)}">x${'<p>x'.repeat(copies - 1)}`;
  const copied = copies * ('data-x'.length + value);
  const shapes = [
    { shape: 'the page', wrap: (html: string) => html },
    { shape: 'a template', wrap: (html: string) => `<template>${html}</template>` },
    { shape: 'nested templates', wrap: (html: string) => `<template><template>${html}</template></template>` },
  ];
  // `total` attribute characters: the copies, plus an <img> whose `alt`
  // makes up the rest. The image is outside any template, so it's read.
  const page = (wrap: (html: string) => string, total: number) =>
    `<img src="b.png" alt="${'a'.repeat(total - copied - 'srcb.pngalt'.length)}">${wrap(formatted)}`;
  const withModes = shapes.flatMap((s) => modes.map((m) => ({ ...s, ...m })));

  // Counted here with querySelectorAll, independently of the bundler's walk.
  const all = (root: ParentNode): Element[] => [...root.querySelectorAll('*')]
    .flatMap((el) => [el, ...(el instanceof HTMLTemplateElement ? all(el.content) : [])]);
  const attributeChars = (root: ParentNode): number => all(root)
    .reduce((sum, el) => sum + [...el.attributes].reduce((n, a) => n + a.name.length + a.value.length, 0), 0);

  it.each(shapes)('builds $shape with as many attribute characters as it claims, mostly parser copies', ({ wrap }) => {
    const html = page(wrap, MAX_ATTRIBUTE_CHARS);
    const doc = parse(html);

    expect(attributeChars(doc)).toBe(MAX_ATTRIBUTE_CHARS);
    expect(all(doc).filter((el) => el.localName === 'b')).toHaveLength(copies);
    expect(html.length).toBeLessThan(300_000);
  }, timeout);

  it.each(shapes)('previews $shape with exactly the most attribute characters', async ({ wrap }) => {
    seedFiles(image);

    const result = await ready('ws', 'reports/page.html', page(wrap, MAX_ATTRIBUTE_CHARS));

    expect(requested()).toEqual(['reports/b.png']);
    expect(result.html).toContain('data:image/png;base64,QkJC');
    expect(result.html.length).toBeGreaterThan(MAX_ATTRIBUTE_CHARS);
  }, timeout);

  it.each(withModes)('shows no preview for $shape, $mode, one attribute character too many, before reading', async ({ wrap, includeOnDemandMedia }) => {
    seedFiles(image);

    const result = await bundleHtmlForPreview('ws', 'reports/page.html', page(wrap, MAX_ATTRIBUTE_CHARS + 1), { includeOnDemandMedia });

    expect(result).toEqual({ status: 'unavailable', error: expect.stringContaining(tooMuch) });
    expect(mockRead).not.toHaveBeenCalled();
  }, timeout);

  it.each(modes)('shows no preview, $mode, for a short page the parser copies into 35 MB', async ({ includeOnDemandMedia }) => {
    seedFiles(image);
    const html = `<img src="b.png"><p><b data-x="${'a'.repeat(250_000)}">x${'<p>x'.repeat(140)}`;
    expect(attributeChars(parse(html))).toBeGreaterThan(MAX_ATTRIBUTE_CHARS);

    const result = await bundleHtmlForPreview('ws', 'reports/page.html', html, { includeOnDemandMedia });

    expect(result).toEqual({ status: 'unavailable', error: expect.stringContaining(tooMuch) });
    expect(mockRead).not.toHaveBeenCalled();
  }, timeout);
});

describe('bundleHtmlForPreview reference budget for scripts and nested CSS', () => {
  it('counts each inline module script, not classic ones, at the budget', async () => {
    const modules = (count: number) => '<script type="module"></script>'.repeat(count);
    const classic = '<script>var x = 1;</script>';

    const atLimit = await bundleHtmlForPreview('ws', 'reports/page.html', modules(MAX_REFERENCES) + classic);
    const pastLimit = await bundleHtmlForPreview('ws', 'reports/page.html', modules(MAX_REFERENCES + 1));

    expect(atLimit.status).toBe('ready');
    expect(pastLimit).toEqual({ status: 'unavailable', error: expect.stringContaining('too many to preview') });
  });

  it('examines each url() of an imported stylesheet once', async () => {
    // The <link> and the @import are two references besides the url()s.
    const seed = (count: number) => seedFiles({
      'reports/outer.css': { mime: 'text/css', text: '@import "inner.css";' },
      'reports/inner.css': { mime: 'text/css', text: '.x{background:url(a.png)}'.repeat(count) },
      'reports/a.png': { mime: 'image/png', base64: 'QUJD' },
    });
    const html = '<link rel="stylesheet" href="outer.css">';

    seed(MAX_REFERENCES - 2);
    const atLimit = await ready('ws', 'reports/page.html', html);
    seed(MAX_REFERENCES - 1);
    const pastLimit = await bundleHtmlForPreview('ws', 'reports/page.html', html);

    expect(atLimit.html.split('data:image/png;base64,QUJD').length - 1).toBe(MAX_REFERENCES - 2);
    expect(pastLimit.status).toBe('unavailable');
  });
});

describe('bundleHtmlForPreview with properties replaced by named elements', () => {
  // In browsers a form control named after a property of its form replaces
  // that property on the form. jsdom does that for the document only, so
  // forms get the browser's lookup here for the names these tests use.
  const FORM_PROPERTIES = ['parentElement', 'nextElementSibling', 'firstElementChild', 'attributes', 'matches', 'localName'];
  beforeEach(() => {
    for (const name of FORM_PROPERTIES) {
      const owner = [Element.prototype, Node.prototype].find((proto) => Object.hasOwn(proto, name))!;
      const builtIn = Object.getOwnPropertyDescriptor(owner, name)!;
      Object.defineProperty(HTMLFormElement.prototype, name, {
        configurable: true,
        get(this: HTMLFormElement): unknown {
          return this.elements.namedItem(name) ?? (builtIn.get ? builtIn.get.call(this) : builtIn.value);
        },
      });
    }
  });
  afterEach(() => {
    for (const name of FORM_PROPERTIES) Reflect.deleteProperty(HTMLFormElement.prototype, name);
  });

  const files = { 'reports/clip.webm': { mime: 'video/webm', base64: 'V0VCTQ==' } };
  const mixed = '<video preload="none" controls><source src="clip.webm"><source src="https://cdn.example/movie"></video>';
  const control = (name: string) => `<form><input name="${name}"></form>`;

  it.each([
    // A walk that climbs through parentElement never leaves the form.
    { place: 'a form ending the page with a control named parentElement', html: mixed + control('parentElement') },
    // A walk that steps through nextElementSibling goes back into the form.
    { place: 'a form with a control named nextElementSibling', html: control('nextElementSibling') + mixed },
    // A walk that descends through firstElementChild skips the media.
    { place: 'a control named firstElementChild after media in its form', html: `<form>${mixed}<input name="firstElementChild"></form>` },
    { place: 'a form with a control named attributes', html: control('attributes') + mixed },
    { place: 'a form with a control named matches', html: control('matches') + mixed },
    { place: 'a form with a control named localName', html: control('localName') + mixed },
    {
      place: 'a form among the media children with a control named nextElementSibling',
      html: '<video preload="none" controls><source src="clip.webm"><form><input name="nextElementSibling"></form>'
        + '<source src="https://cdn.example/movie"></video>',
    },
    // jsdom's own document lookup; a walk starting at its firstElementChild skips what precedes.
    { place: 'an <img name="firstElementChild"> after the media', html: `${mixed}<img name="firstElementChild" alt="">` },
  ])('defers mixed media and finishes with $place', async ({ html }) => {
    seedFiles(files);

    const deferred = await ready('ws', 'reports/page.html', html);

    expect(deferred.onDemandMediaCount).toBe(1);
    expect(deferred.html).not.toContain('cdn.example');
    expect(deferred.html).not.toContain('<source');
    expect(mockRead).not.toHaveBeenCalled();

    const loaded = await ready('ws', 'reports/page.html', html, { includeOnDemandMedia: true });
    const sources = [...parse(loaded.html).querySelectorAll('source')].map((source) => source.getAttribute('src'));

    expect(loaded.onDemandMediaCount).toBe(0);
    expect(sources).toEqual(['data:video/webm;base64,V0VCTQ==', 'https://cdn.example/movie']);
  });

  // html, head, body, the form and its two controls are six more elements.
  const withForm = (fillers: number) => `${'<i></i>'.repeat(fillers)}<form><input name="parentElement"><input name="attributes"></form>`;

  it('previews a page with a form at exactly the element budget', async () => {
    seedFiles({});

    const result = await ready('ws', 'reports/page.html', withForm(MAX_ELEMENTS - 6));

    expect(result.html).toContain('name="attributes"');
  });

  it('counts a form and its controls against the element budget', async () => {
    seedFiles({});

    const result = await bundleHtmlForPreview('ws', 'reports/page.html', withForm(MAX_ELEMENTS - 5));

    expect(result).toEqual({ status: 'unavailable', error: expect.stringContaining('elements, too many to preview') });
  });
});

describe('bundleHtmlForPreview declarative shadow DOM', () => {
  const files = {
    'reports/a.css': { mime: 'text/css', text: '.a{}' },
    'reports/a.png': { mime: 'image/png', base64: 'QUJD' },
    'reports/app.js': { mime: 'text/javascript', text: 'void 0;' },
    'reports/clip.webm': { mime: 'video/webm', base64: 'V0VCTQ==' },
  };
  // Local files each mode would read, ahead of the shadow root.
  const before = '<link rel="stylesheet" href="a.css"><img src="a.png" alt="">';
  // As the serializer writes it, so ordinary template contents compare equal.
  const mixed = '<video preload="none" controls=""><source src="clip.webm"><source src="https://cdn.example/movie"></video>';
  const script = '<script src="app.js"></script>';
  const modes = [
    { mode: 'deferred', includeOnDemandMedia: false },
    { mode: 'embedded', includeOnDemandMedia: true },
  ];
  const cases = [
    { root: 'an open root of media', html: `<div><template shadowrootmode="open">${mixed}</template></div>` },
    { root: 'a closed root of media', html: `<div><template shadowrootmode="closed">${mixed}</template></div>` },
    { root: 'an open root of a local script', html: `<div><template shadowrootmode="open">${script}</template></div>` },
    { root: 'a root of plain text', html: '<div><template shadowrootmode="open"><p>text</p></template></div>' },
    { root: 'a root spelled in upper case', html: `<div><template SHADOWROOTMODE="Closed">${mixed}</template></div>` },
    // The frame would leave these inert; they're refused all the same.
    { root: 'a root with an invalid mode', html: `<div><template shadowrootmode="none">${mixed}</template></div>` },
    { root: 'a root with the older attribute', html: `<div><template shadowroot="open">${mixed}</template></div>` },
    { root: 'a root in a root', html: `<div><template shadowrootmode="open"><p><template shadowrootmode="closed">${mixed}</template></p></template></div>` },
    { root: 'a root in an ordinary template', html: `<template><div><template shadowrootmode="open">${mixed}</template></div></template>` },
    { root: 'a root two ordinary templates deep', html: `<template><template><b><template shadowrootmode="closed">${script}</template></b></template></template>` },
    { root: 'an SVG template', html: '<svg><template shadowrootmode="open"><circle r="1"></circle></template></svg>' },
    { root: 'a MathML template', html: '<math><template shadowrootmode="open"><mi>x</mi></template></math>' },
  ].flatMap((item) => modes.map((mode) => ({ ...item, ...mode })));

  it.each(cases)('shows the source, reading nothing, for $root ($mode)', async ({ html, includeOnDemandMedia }) => {
    seedFiles(files);

    const result = await bundleHtmlForPreview('ws', 'reports/page.html', before + html, { includeOnDemandMedia });

    expect(result).toEqual({
      status: 'unavailable',
      error: 'This page uses declarative shadow DOM (<template shadowrootmode>), whose contents the preview can’t prepare.',
    });
    expect(mockRead).not.toHaveBeenCalled();
  });

  it.each(modes)('leaves ordinary templates and lookalike attributes as before ($mode)', async ({ includeOnDemandMedia }) => {
    seedFiles(files);
    const html = [
      `<template id="plain">${mixed}${script}</template>`,
      `<template id="data" data-shadowrootmode="open">${mixed}</template>`,
      '<div id="host" shadowrootmode="open" shadowroot="open"></div>',
      '<img src="a.png" alt="">',
    ].join('');

    const result = await ready('ws', 'reports/page.html', html, { includeOnDemandMedia });
    const doc = parse(result.html);
    const contents = (id: string) => (doc.getElementById(id) as HTMLTemplateElement).innerHTML;

    expect(contents('plain')).toBe(mixed + script);
    expect(contents('data')).toBe(mixed);
    expect(doc.getElementById('host')!.getAttribute('shadowrootmode')).toBe('open');
    expect(doc.querySelector('img')!.getAttribute('src')).toBe('data:image/png;base64,QUJD');
    expect(result.onDemandMediaCount).toBe(0);
    expect(requested()).toEqual(['reports/a.png']);
  });
});

describe('bundleHtmlForPreview URLs with surrounding whitespace', () => {
  // The URL parser drops leading and trailing spaces and controls and any
  // tab or newline, so each of these names reports/clip.mp4, as written
  // without them.
  const fallback = 'https://cdn.example/fallback.mp4';
  const spellings: [string, string][] = [
    ['unspaced', 'clip.mp4'],
    ['spaced', ' clip.mp4 '],
    ['tab and newline around', '\n\tclip.mp4\t'],
    ['a tab inside', 'cl\tip.mp4'],
    ['a control before', '\u0001clip.mp4'],
  ];
  const files = { 'reports/clip.mp4': { mime: 'video/mp4', base64: 'TVA0' } };
  const pageWith = (source: string) =>
    `<video id="v" preload="none" controls><source src="${source}" type="video/mp4"><source src="${fallback}"></video>`;

  it.each(spellings)('source %s: reads nothing before Load media', async (_name, source) => {
    seedFiles(files);

    const result = await ready('ws', 'reports/page.html', pageWith(source));

    expect(mockRead).not.toHaveBeenCalled();
    expect(parse(result.html).querySelectorAll('#v source')).toHaveLength(0);
    expect(result.html).not.toContain(fallback);
    expect(result.onDemandMediaCount).toBe(1);
  });

  it.each(spellings)('source %s: embeds the local source first on Load media', async (_name, source) => {
    seedFiles(files);

    const result = await ready('ws', 'reports/page.html', pageWith(source), { includeOnDemandMedia: true });

    expect([...parse(result.html).querySelectorAll('#v source')].map((s) => s.getAttribute('src')))
      .toEqual(['data:video/mp4;base64,TVA0', fallback]);
    expect(requested()).toEqual(['reports/clip.mp4']);
    expect(result.failedPaths).toEqual([]);
  });

  it('reads every kind of local reference without its surrounding whitespace', async () => {
    seedFiles({
      'reports/style.css': { mime: 'text/css', text: '.s{background:url(" s.png ")}' },
      'reports/s.png': { mime: 'image/png', base64: 'UzE=' },
      'reports/b.png': { mime: 'image/png', base64: 'QjE=' },
      'reports/app.js': { mime: 'text/javascript', text: 'window.x=1' },
      'reports/a.png': { mime: 'image/png', base64: 'QTE=' },
      'reports/p.png': { mime: 'image/png', base64: 'UDE=' },
      'reports/icon.png': { mime: 'image/png', base64: 'STE=' },
      'reports/i.png': { mime: 'image/png', base64: 'aTE=' },
    });
    const page = [
      '<link rel="stylesheet" href=" style.css ">',
      `<style>.b{background:url(' b.png ')}</style>`,
      '<link rel="icon" href="\ticon.png\n">',
      '<script src=" app.js?v=1 "></script>',
      '<img id="img" src=" a.png ">',
      '<video id="vid" poster=" p.png "></video>',
      `<div id="inline" style="background:url(' i.png ')"></div>`,
    ].join('');

    const result = await ready('ws', 'reports/page.html', page);

    expect(new Set(requested())).toEqual(new Set([
      'reports/style.css', 'reports/s.png', 'reports/b.png', 'reports/icon.png',
      'reports/app.js', 'reports/a.png', 'reports/p.png', 'reports/i.png',
    ]));
    expect(result.failedPaths).toEqual([]);
    const doc = parse(result.html);
    expect(doc.getElementById('img')!.getAttribute('src')).toBe('data:image/png;base64,QTE=');
    expect(doc.getElementById('vid')!.getAttribute('poster')).toBe('data:image/png;base64,UDE=');
    expect(doc.querySelector('link[rel="icon"]')!.getAttribute('href')).toBe('data:image/png;base64,STE=');
    expect(doc.querySelector('script')!.getAttribute('src')).toContain('data:text/javascript;charset=utf-8;base64,');
    expect(result.html).toContain('url("data:image/png;base64,UzE=")');
    expect(result.html).toContain('url("data:image/png;base64,QjE=")');
    expect(doc.getElementById('inline')!.getAttribute('style')).toContain('data:image/png;base64,aTE=');
  });

  it('decodes escapes in a spaced reference once', async () => {
    seedFiles({
      'reports/my clip.png': { mime: 'image/png', base64: 'U1BD' },
      'reports/my%20clip.png': { mime: 'image/png', base64: 'UENU' },
    });

    const result = await ready('ws', 'reports/page.html', '<img id="a" src=" my%20clip.png "><img id="b" src=" my%2520clip.png ">');

    const doc = parse(result.html);
    expect(doc.getElementById('a')!.getAttribute('src')).toBe('data:image/png;base64,U1BD');
    expect(doc.getElementById('b')!.getAttribute('src')).toBe('data:image/png;base64,UENU');
    expect(new Set(requested())).toEqual(new Set(['reports/my clip.png', 'reports/my%20clip.png']));
  });

  it('leaves a spaced remote URL as written', async () => {
    seedFiles(files);
    const page = [
      `<video id="v" preload="none"><source src=" clip.mp4 "><source src=" ${fallback} "></video>`,
      `<img id="remote" src=" https://cdn.example/a.png ">`,
    ].join('');

    const result = await ready('ws', 'reports/page.html', page);

    const doc = parse(result.html);
    expect(mockRead).not.toHaveBeenCalled();
    expect(doc.getElementById('remote')!.getAttribute('src')).toBe(' https://cdn.example/a.png ');
    expect(result.html).not.toContain(fallback);
  });
});

describe('bundleHtmlForPreview local URL spellings', () => {
  // A local reference is a URL relative to its file's directory, decoded
  // once into a workspace path: `my%20clip.mp4` and `my clip.mp4` name
  // `my clip.mp4`; a file literally named `my%20clip.mp4` is `my%2520clip.mp4`.
  const fallback = 'https://cdn.example/fallback.mp4';
  const spaced = { mime: 'video/mp4', base64: 'U1BD' };
  const literal = { mime: 'video/mp4', base64: 'UENU' };
  const setups: { files: string; table: Record<string, Entry> }[] = [
    { files: 'only the spaced file', table: { 'reports/my clip.mp4': spaced } },
    { files: 'both files', table: { 'reports/my clip.mp4': spaced, 'reports/my%20clip.mp4': literal } },
  ];
  const cases = setups.flatMap((setup) => ['my%20clip.mp4', 'my clip.mp4'].map((source) => ({ ...setup, source })));
  const pageWith = (source: string) =>
    `<video id="v" preload="none" controls><source src="${source}" type="video/mp4"><source src="${fallback}"></video>`;

  it.each(cases)('source $source, $files: reads nothing before Load media', async ({ table, source }) => {
    seedFiles(table);

    const result = await ready('ws', 'reports/page.html', pageWith(source));

    expect(mockRead).not.toHaveBeenCalled();
    expect(parse(result.html).querySelectorAll('#v source')).toHaveLength(0);
    expect(result.html).not.toContain(fallback);
    expect(result.onDemandMediaCount).toBe(1);
  });

  it.each(cases)('source $source, $files: embeds the spaced file first on Load media', async ({ table, source }) => {
    seedFiles(table);

    const result = await ready('ws', 'reports/page.html', pageWith(source), { includeOnDemandMedia: true });

    expect([...parse(result.html).querySelectorAll('#v source')].map((s) => s.getAttribute('src')))
      .toEqual(['data:video/mp4;base64,U1BD', fallback]);
    expect(requested()).toEqual(['reports/my clip.mp4']);
    expect(result.failedPaths).toEqual([]);
  });

  it.each([
    ['a%23b.png', 'reports/a#b.png'],
    ['a%3Fb.png', 'reports/a?b.png'],
    ['100%25.png', 'reports/100%.png'],
    ['a#b.png', 'reports/a'],
    ['a?b.png', 'reports/a'],
    ['a//b.png', 'reports/a/b.png'],
    ['a\\b.png', 'reports/a/b.png'],
    ['%2e%2e/x.png', 'x.png'],
    ['../../../x.png', 'x.png'],
    ['caf%C3%A9.png', 'reports/café.png'],
    ['café.png', 'reports/café.png'],
  ])('reads %s as the browser resolves it, file %s', async (ref, path) => {
    seedFiles({ [path]: { mime: 'image/png', base64: 'T0s=' } });

    const result = await ready('ws', 'reports/page.html', `<img src="${ref}">`);

    expect(requested()).toEqual([path]);
    expect(parse(result.html).querySelector('img')!.getAttribute('src')).toBe('data:image/png;base64,T0s=');
    expect(result.failedPaths).toEqual([]);
  });

  it.each([
    ['a lone %', 'a%.png'],
    ['a malformed escape', 'a%zz.png'],
    ['a truncated UTF-8 sequence', 'caf%C3.png'],
    ['an invalid UTF-8 byte', '%FF.png'],
    ['an encoded surrogate', '%ED%A0%80.png'],
    ['an escaped NUL', 'a%00.png'],
    ['an escaped slash', 'a%2Fb.png'],
    ['an escaped backslash', 'a%5Cb.png'],
    ['an escaped slash between dots', '..%2F..%2Fsecret.png'],
  ])('reads nothing for %s and drops every use of it', async (_name, ref) => {
    seedFiles({ 'reports/a.png': { mime: 'image/png', base64: 'QQ==' } });
    const html = [
      `<img id="img" src="${ref}">`,
      `<link rel="stylesheet" href="${ref}">`,
      `<link rel="icon" id="icon" href="${ref}">`,
      `<script id="classic" src="${ref}"></script>`,
      `<script id="module" type="module" src="${ref}"></script>`,
      `<div id="inline" style="background:url('${ref}')"></div>`,
      `<img id="set" srcset="${ref} 1x, a.png 2x">`,
    ].join('');

    const result = await ready('ws', 'reports/page.html', html);

    const doc = parse(result.html);
    expect(requested()).toEqual(['reports/a.png']);
    expect(result.failedPaths).toEqual([`reports/${ref}`]);
    expect(doc.getElementById('img')!.hasAttribute('src')).toBe(false);
    expect(doc.querySelector('link[rel="stylesheet"]')!.hasAttribute('href')).toBe(false);
    expect(doc.getElementById('icon')!.hasAttribute('href')).toBe(false);
    expect(doc.getElementById('classic')!.hasAttribute('src')).toBe(false);
    expect(doc.getElementById('module')!.hasAttribute('src')).toBe(false);
    expect(doc.getElementById('set')!.getAttribute('srcset')).toBe('data:image/png;base64,QQ== 2x');
    expect(result.html).not.toContain(ref);
  });

  it.each([
    ['a leading backslash', '\\x.png'],
    ['a scheme-relative URL behind a control', '\u0001//evil.example/x.png'],
    ['a scheme-relative URL with backslashes', '\\\\evil.example\\x.png'],
  ])('leaves %s to the frame, reading nothing', async (_name, ref) => {
    seedFiles({ 'x.png': { mime: 'image/png', base64: 'QQ==' } });

    const result = await ready('ws', 'reports/page.html', `<img id="img" src="${ref}">`);

    expect(mockRead).not.toHaveBeenCalled();
    expect(result.failedPaths).toEqual([]);
    expect(parse(result.html).getElementById('img')!.getAttribute('src')).toBe(ref);
  });

  describe('module scripts', () => {
    const code = (text: string) => `data:text/javascript;charset=utf-8;base64,${b64(text)}`;
    const files = {
      'reports/a b.js': { mime: 'text/javascript', text: 'parent.postMessage("SPACE", "*")' },
      'reports/a%20b.js': { mime: 'text/javascript', text: 'parent.postMessage("PERCENT", "*")' },
    };

    it('gives every spelling of one module URL one data: URL from one read', async () => {
      seedFiles(files);
      const html = [
        '<script type="module" src="a b.js" id="raw"></script>',
        '<script type="module" src="a%20b.js" id="encoded"></script>',
        '<script type="module" src="./x/../a%20b.js" id="climb"></script>',
        '<script type="module" src="a%2520b.js" id="literal"></script>',
        '<script type="module" src="a%20b.js?v=1" id="query"></script>',
        '<script type="module" src="a%20b.js#x" id="hash"></script>',
        '<script src="a b.js" id="classic-raw"></script>',
        '<script src="a%20b.js" id="classic-encoded"></script>',
      ].join('');

      const result = await ready('ws', 'reports/page.html', html);

      const doc = parse(result.html);
      const src = (id: string) => doc.getElementById(id)!.getAttribute('src');
      const spacedCode = code(files['reports/a b.js'].text);
      // The browser serializes `a b.js` as `a%20b.js`: one module, run once.
      expect(src('raw')).toBe(`${spacedCode}#m1`);
      expect(src('encoded')).toBe(src('raw'));
      expect(src('climb')).toBe(src('raw'));
      expect(src('literal')).toBe(`${code(files['reports/a%20b.js'].text)}#m2`);
      expect(src('query')).toBe(`${spacedCode}#m3`);
      expect(src('hash')).toBe(`${spacedCode}#m4`);
      // Classic scripts run once per element and carry no fragment.
      expect(src('classic-raw')).toBe(spacedCode);
      expect(src('classic-encoded')).toBe(spacedCode);
      expect(mockRead).toHaveBeenCalledTimes(2);
      expect(new Set(requested())).toEqual(new Set(['reports/a b.js', 'reports/a%20b.js']));
    });

    it('charges every use of a shared module URL against the budget', async () => {
      // Each data: URL is just over a third of the budget, so two fit.
      const base64 = 'A'.repeat(4 * Math.floor(MAX_EMBEDDED_CHARS / 12));
      seedFiles({ 'reports/big.js': { mime: 'text/javascript', base64 } });
      const html = ['big.js', './big.js', 'x/../big.js']
        .map((src, i) => `<script type="module" src="${src}" id="s${i}"></script>`).join('');

      const result = await ready('ws', 'reports/page.html', html);

      expect(result.html.split('src="data:text/javascript;charset=utf-8;base64,').length - 1).toBe(2);
      expect(result.html.split('#m1"').length - 1).toBe(2);
      expect(result.omittedCount).toBe(1);
      expect(mockRead).toHaveBeenCalledTimes(1);
      expect(result.html).not.toContain('big.js');
    });

    it('fails every use of a module URL together, after one read', async () => {
      seedFiles({});
      const html = '<script type="module" src="gone.js" id="a"></script><script type="module" src="./gone.js" id="b"></script>';

      const result = await ready('ws', 'reports/page.html', html);

      const doc = parse(result.html);
      expect(doc.getElementById('a')!.hasAttribute('src')).toBe(false);
      expect(doc.getElementById('b')!.hasAttribute('src')).toBe(false);
      expect(requested()).toEqual(['reports/gone.js']);
      expect(result.failedPaths).toEqual(['reports/gone.js']);
    });
  });
});

describe('bundleHtmlForPreview malformed input', () => {
  // Each takes at least quadratic time where a failed match rescans what
  // an earlier one already read.
  const whitespace = ' \t\n'.repeat(20_000);

  it.each([
    ['an unterminated url()', `.a{background:url(${whitespace}`],
    ['an unterminated @import url()', `@import url(${whitespace}`],
    ['whitespace before a missing semicolon', `@import "a.css"${whitespace}`],
    ['many url( with no closing parenthesis', 'url(a'.repeat(100_000)],
    ['many @import with no semicolon', '@import "a.css" '.repeat(40_000)],
    ['a no-break space run in an invalid url()', `.a{background:url(${'\u00a0'.repeat(60_000)} x)}`],
  ])('scans %s in linear time', async (_name, css) => {
    seedFiles({ 'reports/a.css': { mime: 'text/css', text: '.a{}' } });

    const started = performance.now();
    const result = await ready('ws', 'reports/page.html', `<style>${css}</style>`);
    const elapsed = performance.now() - started;

    expect(mockRead).not.toHaveBeenCalled();
    expect(parse(result.html).querySelector('style')!.textContent).toBe(css);
    expect(elapsed).toBeLessThan(1000);
  });

  it('drops a long run of trailing commas from a srcset candidate in linear time', async () => {
    const commas = ','.repeat(100_000);
    seedFiles({});

    const started = performance.now();
    const result = await ready('ws', 'reports/page.html', `<img srcset="a${commas}b,">`);
    const elapsed = performance.now() - started;

    expect(mockRead).toHaveBeenCalledWith('ws', `reports/a${commas}b`);
    expect(parse(result.html).querySelector('img')!.getAttribute('srcset')).toBe('');
    expect(elapsed).toBeLessThan(1000);
  });

  it('drops the trailing commas of ordinary srcset candidates', async () => {
    seedFiles({
      'reports/a.png': { mime: 'image/png', base64: 'QUJD' },
      'reports/b.png': { mime: 'image/png', base64: 'QkJC' },
    });

    const result = await ready('ws', 'reports/page.html', '<img srcset="a.png,,, b.png 2x">');

    expect(parse(result.html).querySelector('img')!.getAttribute('srcset'))
      .toBe('data:image/png;base64,QUJD, data:image/png;base64,QkJC 2x');
  });
});

describe('resolveWorkspacePath', () => {
  it('resolves a sibling link against the current file directory', () => {
    expect(resolveWorkspacePath('reports/index.html', '2026-05-31.html')).toBe(
      'reports/2026-05-31.html',
    );
  });

  it('handles ./ and ../ and nested segments', () => {
    expect(resolveWorkspacePath('reports/index.html', './a.html')).toBe('reports/a.html');
    expect(resolveWorkspacePath('reports/index.html', '../top.html')).toBe('top.html');
    expect(resolveWorkspacePath('reports/index.html', 'sub/deep.html')).toBe('reports/sub/deep.html');
  });

  it('strips query and fragment', () => {
    expect(resolveWorkspacePath('reports/index.html', '2026-05-31.html?v=2#top')).toBe(
      'reports/2026-05-31.html',
    );
  });

  it('treats a leading slash as workspace-root-relative', () => {
    expect(resolveWorkspacePath('reports/sub/page.html', '/reports/index.html')).toBe(
      'reports/index.html',
    );
  });

  it('returns empty for an empty or hash-only href', () => {
    expect(resolveWorkspacePath('reports/index.html', '')).toBe('');
    expect(resolveWorkspacePath('reports/index.html', '#section')).toBe('');
  });
});

describe('isWorkspaceRelativeHref', () => {
  it('accepts relative and root-absolute paths', () => {
    expect(isWorkspaceRelativeHref('ARCHITECTURE.md')).toBe(true);
    expect(isWorkspaceRelativeHref('./docs/x.md')).toBe(true);
    expect(isWorkspaceRelativeHref('../top.md')).toBe(true);
    expect(isWorkspaceRelativeHref('/reports/index.html')).toBe(true);
  });

  it('rejects external links, anchors, and empties', () => {
    expect(isWorkspaceRelativeHref('https://example.com')).toBe(false);
    expect(isWorkspaceRelativeHref('mailto:a@b.com')).toBe(false);
    expect(isWorkspaceRelativeHref('//cdn.example.com/x')).toBe(false);
    expect(isWorkspaceRelativeHref('#section')).toBe(false);
    expect(isWorkspaceRelativeHref('')).toBe(false);
    expect(isWorkspaceRelativeHref(null)).toBe(false);
  });
});
