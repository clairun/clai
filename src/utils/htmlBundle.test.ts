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

  it('does not embed a deferred file through a matching preload hint', async () => {
    seedFiles(files);
    const withHint = `<link rel="preload" as="video" href="./clip.mp4?v=1" id="hint">${page}`;

    const deferred = await ready('ws', 'reports/page.html', withHint);

    expect(parse(deferred.html).getElementById('hint')!.hasAttribute('href')).toBe(false);
    expect(mockRead.mock.calls.map((c) => c[1])).not.toContain('reports/clip.mp4');

    const loaded = await ready('ws', 'reports/page.html', withHint, { includeOnDemandMedia: true });

    expect(parse(loaded.html).getElementById('hint')!.getAttribute('href')).toBe('data:video/mp4;base64,TVA0');
  });

  // Playing a list whose local sources were deferred would fetch a remote
  // fallback, so the whole list waits, and so do preload hints for it.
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
    expect(result.html).not.toContain(fallback);
    expect(doc.querySelectorAll('#list source, #attr source')).toHaveLength(0);
    expect(doc.getElementById('attr')!.hasAttribute('src')).toBe(false);
    expect(doc.getElementById('hint')!.hasAttribute('href')).toBe(false);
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

  it('drops preload hints for a deferred remote source however its URL is written, but not for another resource', async () => {
    seedFiles(files);
    const hint = (id: string, href: string) => `<link rel="preload" as="video" id="${id}" href="${href}">`;
    const html = [
      hint('fragment', 'http://example.com/a/clip.mp4?v=2#t=10'),
      hint('host', 'HTTP://EXAMPLE.com:80/a/clip.mp4?v=2'),
      hint('dots', 'http://example.com/a/b/../clip.mp4?v=2'),
      hint('other-query', 'http://example.com/a/clip.mp4?v=3'),
      // An http fetch may be upgraded to this.
      hint('upgraded', 'https://example.com/a/clip.mp4?v=2'),
      hint('other-port', 'http://example.com:8080/a/clip.mp4?v=2'),
      // The upgrade fetches port 80 on 443, never on 80.
      hint('https-port-80', 'https://example.com:80/a/clip.mp4?v=2'),
      '<video preload="none"><source src="clip.webm">',
      '<source src="http://Example.COM:80/a/./clip.mp4?v=2#t=5"></video>',
    ].join('');

    const result = await ready('ws', 'reports/page.html', html);

    const doc = parse(result.html);
    const kept = (id: string) => doc.getElementById(id)!.hasAttribute('href');
    expect(['fragment', 'host', 'dots', 'upgraded'].map(kept)).toEqual([false, false, false, false]);
    expect(['other-query', 'other-port', 'https-port-80'].map(kept)).toEqual([true, true, true]);
  });

  // The frame resolves remote URLs against the page's first <base href>,
  // or, without one, against this document's base, as a srcDoc frame does.
  const preloadHint = (id: string, href: string) => `<link rel="preload" as="video" id="${id}" href="${href}">`;
  const deferredList = (...remote: string[]) =>
    `<video class="list" preload="none"><source src="clip.webm">${remote.map((src) => `<source src="${src}">`).join('')}</video>`;
  const hrefsKept = (html: string, ids: string[]) => {
    const doc = parse(html);
    return Object.fromEntries(ids.map((id) => [id, doc.getElementById(id)!.hasAttribute('href')]));
  };

  const responsiveHint = (id: string, imagesrcset: string, href?: string) =>
    `<link rel="preload" as="image" id="${id}" imagesrcset="${imagesrcset}" imagesizes="50vw"${href ? ` href="${href}"` : ''}>`;
  const hintAttributes = (html: string, id: string) => {
    const link = parse(html).getElementById(id)!;
    return ['href', 'imagesrcset', 'imagesizes'].filter((name) => link.hasAttribute(name));
  };

  it('drops hints for a deferred http source however they spell it under an http <base href>', async () => {
    seedFiles(files);
    const html = [
      '<base href="http://cdn.example/media/">',
      preloadHint('scheme-relative', '//cdn.example/clip.mp4'),
      preloadHint('root-relative', '/clip.mp4'),
      preloadHint('same-scheme', 'http:/clip.mp4'),
      preloadHint('backslashes', 'http:\\\\cdn.example\\clip.mp4'),
      preloadHint('spelled', 'HTTP://CDN.example:80/media/../clip.mp4#t=1'),
      preloadHint('https', 'https://cdn.example/clip.mp4'),
      preloadHint('https-port-80', 'https://cdn.example:80/clip.mp4'),
      preloadHint('query', '//cdn.example/clip.mp4?v=2'),
      preloadHint('other', '/other.mp4'),
      deferredList('http://cdn.example/clip.mp4'),
    ].join('');
    const ids = ['scheme-relative', 'root-relative', 'same-scheme', 'backslashes', 'spelled', 'https', 'https-port-80', 'query', 'other'];

    const deferred = await ready('ws', 'reports/page.html', html);

    expect(hrefsKept(deferred.html, ids)).toEqual({
      'scheme-relative': false,
      'root-relative': false,
      'same-scheme': false,
      backslashes: false,
      spelled: false,
      https: false,
      'https-port-80': true,
      query: true,
      other: true,
    });
    expect(parse(deferred.html).querySelectorAll('.list source')).toHaveLength(0);
    expect(mockRead).not.toHaveBeenCalled();

    const loaded = await ready('ws', 'reports/page.html', html, { includeOnDemandMedia: true });

    expect(Object.values(hrefsKept(loaded.html, ids))).toEqual(ids.map(() => true));
    expect([...parse(loaded.html).querySelectorAll('.list source')].map((s) => s.getAttribute('src'))).toEqual([
      'data:video/webm;base64,V0VCTQ==',
      'http://cdn.example/clip.mp4',
    ]);
  });

  it('drops explicit http hints for protocol- and root-relative deferred sources under an http <base href>', async () => {
    seedFiles(files);
    const html = [
      '<base href="http://cdn.example/media/">',
      preloadHint('a', 'http://cdn.example/a.mp4'),
      preloadHint('b', 'http://cdn.example/b.mp4?v=1#t=2'),
      preloadHint('https', 'https://cdn.example/a.mp4'),
      preloadHint('other-query', 'http://cdn.example/b.mp4?v=2'),
      deferredList('//cdn.example/a.mp4', '/b.mp4?v=1'),
    ].join('');

    const result = await ready('ws', 'reports/page.html', html);

    expect(hrefsKept(result.html, ['a', 'b', 'https', 'other-query'])).toEqual({
      a: false,
      b: false,
      https: false,
      'other-query': true,
    });
  });

  it("resolves remote URLs against this document's base when the page has no <base href>", async () => {
    seedFiles(files);
    // The frame's parent is the app's http address in development, and the
    // test document is http too.
    const parent = new URL(document.baseURI);
    expect(parent.protocol).toBe('http:');
    const html = [
      preloadHint('explicit', `http://${parent.host}/clip.mp4`),
      preloadHint('root', '/clip.mp4'),
      preloadHint('https', `https://${parent.host}/clip.mp4`),
      preloadHint('other', `https://${parent.host}/other.mp4`),
      deferredList(`//${parent.host}/clip.mp4`),
    ].join('');

    const result = await ready('ws', 'reports/page.html', html);

    expect(hrefsKept(result.html, ['explicit', 'root', 'https', 'other'])).toEqual({ explicit: false, root: false, https: false, other: true });
  });

  it('uses the first <base> with an href, resolved against the fallback, and keys the base itself', async () => {
    seedFiles(files);
    const html = [
      '<base target="_blank">',
      '<base href="//first.example/media/clip.mp4?v=1">',
      '<base href="http://second.example/">',
      preloadHint('first', 'http://first.example/x.mp4'),
      preloadHint('second', 'http://second.example/x.mp4'),
      preloadHint('self', 'http://first.example/media/clip.mp4?v=1#t=3'),
      preloadHint('self-other-query', 'http://first.example/media/clip.mp4?v=2'),
      // `#t=2` fetches the base's own address.
      deferredList('/x.mp4', '#t=2'),
    ].join('');

    const result = await ready('ws', 'reports/page.html', html);

    expect(hrefsKept(result.html, ['first', 'second', 'self', 'self-other-query'])).toEqual({
      first: false,
      second: true,
      self: false,
      'self-other-query': true,
    });
  });

  it.each([
    { kind: 'data:', href: 'data:text/html,x' },
    { kind: 'javascript:', href: 'javascript:void(0)' },
    { kind: 'spaced upper-case data:', href: ' DATA:,foo' },
    { kind: 'tab-led mixed-case javascript:', href: '\tJavaScript:void(0)' },
  ])('ignores a $kind <base href> and every later <base>, as the frame does', async ({ href }) => {
    seedFiles(files);
    const parent = new URL(document.baseURI);
    expect(parent.protocol).toBe('http:');
    // The frame resolves against its http parent, so `//host/a` is http,
    // and `/a.mp4` is on the parent's host, not cdn.example.
    const html = [
      `<base href="${href}">`,
      '<base href="https://cdn.example/">',
      preloadHint('scheme-relative', '//cdn.example/a.mp4'),
      responsiveHint('responsive', '//cdn.example/a.mp4 1x'),
      preloadHint('explicit', 'http://cdn.example/a.mp4#t=1'),
      preloadHint('https', 'https://cdn.example/a.mp4'),
      preloadHint('root', '/a.mp4'),
      preloadHint('other', '//cdn.example/b.mp4'),
      responsiveHint('relative', 'logo.png 1x'),
      deferredList('http://cdn.example/a.mp4'),
    ].join('');

    const deferred = await ready('ws', 'reports/page.html', html);

    expect(hrefsKept(deferred.html, ['scheme-relative', 'explicit', 'https', 'root', 'other'])).toEqual({
      'scheme-relative': false,
      explicit: false,
      https: false,
      root: true,
      other: true,
    });
    expect(hintAttributes(deferred.html, 'responsive')).toEqual([]);
    expect(hintAttributes(deferred.html, 'relative')).toEqual(['imagesrcset', 'imagesizes']);
    expect(parse(deferred.html).querySelectorAll('.list source')).toHaveLength(0);

    const loaded = await ready('ws', 'reports/page.html', html, { includeOnDemandMedia: true });

    expect(Object.values(hrefsKept(loaded.html, ['scheme-relative', 'explicit', 'https', 'other']))).toEqual([true, true, true, true]);
    expect([...parse(loaded.html).querySelectorAll('.list source')].map((s) => s.getAttribute('src'))).toEqual([
      'data:video/webm;base64,V0VCTQ==',
      'http://cdn.example/a.mp4',
    ]);
  });

  it('resolves root- and scheme-relative hints under a custom <base href> with a host and no path', async () => {
    seedFiles(files);
    // `custom://host` has no opaque path: `/x` and `//host/x` land on it.
    const html = [
      '<base href="custom://host">',
      preloadHint('scheme-relative', '//host/movie'),
      preloadHint('root-relative', '/movie'),
      preloadHint('other-host', '//other/movie'),
      preloadHint('other-path', '/movie2'),
      deferredList('custom://host/movie'),
    ].join('');
    const ids = ['scheme-relative', 'root-relative', 'other-host', 'other-path'];

    const deferred = await ready('ws', 'reports/page.html', html);

    expect(hrefsKept(deferred.html, ids)).toEqual({
      'scheme-relative': false,
      'root-relative': false,
      'other-host': true,
      'other-path': true,
    });

    const loaded = await ready('ws', 'reports/page.html', html, { includeOnDemandMedia: true });

    expect(Object.values(hrefsKept(loaded.html, ids))).toEqual([true, true, true, true]);
  });

  // DOMParser reads <noscript> content as markup; the frame, which runs
  // scripts, reads it as text up to the first </noscript> and the rest as
  // markup. Each `hidden` holds a <base> only one of them would see.
  it.each([
    { place: 'in a body <noscript>', hidden: '<body><noscript><base href="https://other.example/"></noscript>' },
    {
      place: 'after </noscript> in a comment',
      hidden: '<noscript><!--</noscript><base href="https://other.example/">'
        + '<link rel="preload" as="video" id="smuggled" href="https://cdn.example/movie">--></noscript>',
    },
    {
      place: 'after </noscript> in a template',
      hidden: '<template><noscript><!--</noscript></template><base href="https://other.example/">--></noscript></template>',
    },
  ])('matches hints against the <base> the frame sees, with a <base> $place', async ({ hidden }) => {
    seedFiles(files);
    const html = [
      hidden,
      '<base href="https://cdn.example/">',
      preloadHint('same', '/movie'),
      preloadHint('path', '/elsewhere'),
      preloadHint('host', 'https://another.example/movie'),
      deferredList('https://cdn.example/movie'),
      '<svg><noscript id="svg-noscript"></noscript></svg>',
    ].join('');
    const ids = ['same', 'path', 'host'];
    // Only the SVG one, which both parse alike, is left.
    const leftAlike = (out: string) => {
      expect(out.match(/<noscript/gi)).toHaveLength(1);
      expect(parse(out).getElementById('svg-noscript')?.namespaceURI).toBe('http://www.w3.org/2000/svg');
      // The hidden <base>; another.example, the unrelated hint, stays.
      expect(out).not.toContain('https://other.example/');
      expect(out).toContain('https://another.example/movie');
      expect(out).not.toContain('smuggled');
    };

    const deferred = await ready('ws', 'reports/page.html', html);

    leftAlike(deferred.html);
    expect(hrefsKept(deferred.html, ids)).toEqual({ same: false, path: true, host: true });
    expect(parse(deferred.html).querySelectorAll('.list source')).toHaveLength(0);

    const loaded = await ready('ws', 'reports/page.html', html, { includeOnDemandMedia: true });

    leftAlike(loaded.html);
    expect(Object.values(hrefsKept(loaded.html, ids))).toEqual([true, true, true]);
    expect([...parse(loaded.html).querySelectorAll('.list source')].map((el) => el.getAttribute('src'))).toEqual([
      'data:video/webm;base64,V0VCTQ==',
      'https://cdn.example/movie',
    ]);
  });

  // Each hint alone in a page, under a <base> on the deferred source's host.
  it.each([
    { rel: 'prefetch', href: 'https://cdn.example/movie', dropped: true },
    { rel: 'modulepreload', href: '//cdn.example/movie#t=1', dropped: true },
    { rel: 'prefetch next', href: 'movie', dropped: true },
    { rel: 'icon modulepreload', href: '/movie', dropped: true },
    // Link types are ASCII case-insensitive, in selectors too.
    { rel: 'PreFetch', href: 'https://cdn.example/movie', dropped: true },
    { rel: 'Next MODULEPRELOAD', href: '/movie', dropped: true },
    // Fetched as written: it names the deferred local file.
    { rel: 'prefetch', href: 'clip.webm', dropped: true },
    { rel: 'prefetch', href: 'https://cdn.example/other', dropped: false },
    { rel: 'modulepreload', href: 'app.js', dropped: false },
    { rel: 'preconnect', href: 'https://cdn.example/movie', dropped: false },
    { rel: 'dns-prefetch', href: 'https://cdn.example/movie', dropped: false },
    { rel: 'DNS-Prefetch', href: 'https://cdn.example/movie', dropped: false },
  ])('drops a rel="$rel" hint for $href only if it fetches a deferred source', async ({ rel, href, dropped }) => {
    seedFiles(files);
    const html = [
      '<base href="https://cdn.example/">',
      `<link rel="${rel}" id="hint" href="${href}">`,
      deferredList('https://cdn.example/movie'),
    ].join('');

    const deferred = await ready('ws', 'reports/page.html', html);

    expect(parse(deferred.html).getElementById('hint')!.getAttribute('href')).toBe(dropped ? null : href);
    expect(parse(deferred.html).querySelectorAll('.list source')).toHaveLength(0);

    const loaded = await ready('ws', 'reports/page.html', html, { includeOnDemandMedia: true });

    expect(parse(loaded.html).getElementById('hint')!.getAttribute('href')).toBe(href);
    expect([...parse(loaded.html).querySelectorAll('.list source')].map((el) => el.getAttribute('src'))).toEqual([
      'data:video/webm;base64,V0VCTQ==',
      'https://cdn.example/movie',
    ]);
  });

  it('resolves forms that need the base path against a short <base href>', async () => {
    seedFiles(files);
    // `http:x` on an http base resolves against the base's directory.
    const fromSource = [
      '<base href="http://cdn.example/media/">',
      preloadHint('same', 'http://cdn.example/media/clip.mp4'),
      preloadHint('elsewhere', 'https://elsewhere.example/x.mp4'),
      deferredList('http:clip.mp4'),
    ].join('');
    const fromHint = [
      '<base href="http://cdn.example/media/">',
      preloadHint('same', 'http:other.mp4?v=1#t=2'),
      preloadHint('climbs', 'http:../media/other.mp4?v=1'),
      preloadHint('other', 'http:clip.mp4'),
      deferredList('http://cdn.example/media/other.mp4?v=1'),
    ].join('');

    const source = await ready('ws', 'reports/page.html', fromSource);
    const hint = await ready('ws', 'reports/page.html', fromHint);

    expect(hrefsKept(source.html, ['same', 'elsewhere'])).toEqual({ same: false, elsewhere: true });
    expect(hrefsKept(hint.html, ['same', 'climbs', 'other'])).toEqual({ same: false, climbs: false, other: true });
  });

  it('drops only what an uncompared URL may be under a <base href> too long to resolve against', async () => {
    seedFiles(files);
    const long = `http://cdn.example/${'a'.repeat(3000)}/`;
    // `http:clip.mp4` lands somewhere on http://cdn.example, never elsewhere.
    const unknownSource = [
      `<base href="${long}">`,
      preloadHint('same-origin', 'http://cdn.example/x.mp4'),
      responsiveHint('responsive', 'logo.png 1x'),
      preloadHint('other-host', 'http://other.example/x.mp4'),
      preloadHint('elsewhere', 'https://elsewhere.example/x.mp4'),
      preloadHint('other-scheme', 'https://cdn.example/x.mp4'),
      deferredList('http:clip.mp4'),
    ].join('');
    const unknownHint = [
      `<base href="${long}">`,
      preloadHint('relative', 'http:clip.mp4'),
      preloadHint('elsewhere', 'https://elsewhere.example/x.mp4'),
      deferredList('http://cdn.example/x.mp4'),
    ].join('');
    // Nothing deferred on the base's origin: a relative URL can't match.
    const offOrigin = [
      `<base href="${long}">`,
      preloadHint('relative', 'http:clip.mp4'),
      responsiveHint('responsive', 'logo.png 1x'),
      deferredList('https://elsewhere.example/x.mp4'),
    ].join('');

    const fromSource = await ready('ws', 'reports/page.html', unknownSource);
    const fromHint = await ready('ws', 'reports/page.html', unknownHint);
    const fromOffOrigin = await ready('ws', 'reports/page.html', offOrigin);

    expect(hrefsKept(fromSource.html, ['same-origin', 'other-host', 'elsewhere', 'other-scheme'])).toEqual({
      'same-origin': false,
      'other-host': true,
      elsewhere: true,
      // http:clip.mp4 may be upgraded onto https://cdn.example.
      'other-scheme': false,
    });
    expect(hintAttributes(fromSource.html, 'responsive')).toEqual([]);
    expect(hrefsKept(fromHint.html, ['relative', 'elsewhere'])).toEqual({ relative: false, elsewhere: true });
    expect(hrefsKept(fromOffOrigin.html, ['relative'])).toEqual({ relative: true });
    expect(hintAttributes(fromOffOrigin.html, 'responsive')).toEqual(['imagesrcset', 'imagesizes']);
  });

  it('resolves against the whole base only up to a budget, then drops what is left', async () => {
    seedFiles(files);
    const base = `http://cdn.example/${'a'.repeat(2000)}/`;
    const count = 2500;
    const html = [
      `<base href="${base}">`,
      ...Array.from({ length: count }, (_, i) => preloadHint(`h${i}`, `http:x${i}.mp4`)),
      deferredList('/d.mp4'),
    ].join('');
    let parsedChars = 0;
    const RealURL = URL;
    vi.stubGlobal('URL', class extends RealURL {
      constructor(url: string | URL, base?: string | URL) {
        parsedChars += String(url).length + (base === undefined ? 0 : String(base).length);
        super(url, base);
      }
    });
    let result: Awaited<ReturnType<typeof ready>>;
    try {
      result = await ready('ws', 'reports/page.html', html);
    } finally {
      vi.unstubAllGlobals();
    }

    expect(hrefsKept(result.html, ['h0', `h${count - 1}`])).toEqual({ h0: true, [`h${count - 1}`]: false });
    // The budget is 2^22 base characters; the rest is each href, parsed on
    // its own and against the app's short address, the base the frame
    // falls back to.
    expect(parsedChars).toBeLessThan((1 << 22) + count * document.baseURI.length + 100_000);
  });

  it('parses a long <base href> once, not once per reference', async () => {
    seedFiles(files);
    const long = `http://${'u'.repeat(100_000)}@cdn.example/${'a'.repeat(100_000)}/`;
    const count = 200;
    const html = [
      `<base href="${long}">`,
      ...Array.from({ length: count }, (_, i) => preloadHint(`h${i}`, `/x${i}.mp4`)),
      preloadHint('self', long),
      preloadHint('kept', '/kept.mp4'),
      ...Array.from({ length: count }, (_, i) => deferredList(`/x${i}.mp4`, `#t=${i}`)),
    ].join('');
    let parsedChars = 0;
    const RealURL = URL;
    vi.stubGlobal('URL', class extends RealURL {
      constructor(url: string | URL, base?: string | URL) {
        parsedChars += String(url).length + (base === undefined ? 0 : String(base).length);
        super(url, base);
      }
    });
    let result: Awaited<ReturnType<typeof ready>>;
    try {
      result = await ready('ws', 'reports/page.html', html);
    } finally {
      vi.unstubAllGlobals();
    }

    const ids = Array.from({ length: count }, (_, i) => `h${i}`);
    expect(Object.values(hrefsKept(result.html, ids))).toEqual(ids.map(() => false));
    expect(hrefsKept(result.html, ['self', 'kept'])).toEqual({ self: false, kept: true });
    // The base once where it's found, and in the hint that spells it out
    // once for each base the frame may resolve it against; resolving each
    // of 400 references against it would be 400 times.
    expect(parsedChars).toBeLessThan(4 * long.length);
  });

  it('drops a responsive hint whose imagesrcset may fetch a deferred source, with or without href', async () => {
    seedFiles(files);
    const clip = 'http://cdn.example/clip.mp4';
    const html = [
      responsiveHint('bare', `${clip} 1x, http://cdn.example/clip-2x.mp4 2x`),
      responsiveHint('same-href', `${clip} 640w`, clip),
      // Removing only the candidate would leave href to be fetched instead.
      responsiveHint('other-href', `http://cdn.example/a.png 1x, //cdn.example/clip.mp4 2x`, 'http://cdn.example/b.png'),
      responsiveHint('unrelated', 'http://cdn.example/a.png 1x, http://cdn.example/clip.mp4?v=2 2x', 'http://cdn.example/b.png'),
      deferredList(clip),
    ].join('');

    const deferred = await ready('ws', 'reports/page.html', html);

    expect(hintAttributes(deferred.html, 'bare')).toEqual([]);
    expect(hintAttributes(deferred.html, 'same-href')).toEqual([]);
    expect(hintAttributes(deferred.html, 'other-href')).toEqual([]);
    expect(hintAttributes(deferred.html, 'unrelated')).toEqual(['href', 'imagesrcset', 'imagesizes']);
    expect(deferred.html).not.toContain('clip-2x.mp4');

    const loaded = await ready('ws', 'reports/page.html', html, { includeOnDemandMedia: true });

    for (const id of ['same-href', 'other-href', 'unrelated']) {
      expect(hintAttributes(loaded.html, id)).toEqual(['href', 'imagesrcset', 'imagesizes']);
    }
    expect(hintAttributes(loaded.html, 'bare')).toEqual(['imagesrcset', 'imagesizes']);
  });

  it('resolves a relative imagesrcset candidate as the frame does, against this document’s base', async () => {
    seedFiles(files);
    // Candidates are never embedded, so a relative one is fetched from the
    // app's address, where the root-relative deferred source points too.
    const html = [
      responsiveHint('relative', 'clip.ogv 1x'),
      responsiveHint('other', 'poster-a.png 1x'),
      deferredList('/clip.ogv'),
    ].join('');

    const result = await ready('ws', 'reports/page.html', html);

    expect(hintAttributes(result.html, 'relative')).toEqual([]);
    expect(hintAttributes(result.html, 'other')).toEqual(['imagesrcset', 'imagesizes']);
  });

  it('parses a long authored scheme once, not once per root- or scheme-relative reference', async () => {
    seedFiles(files);
    const scheme = `s${'a'.repeat(10_000)}`;
    const count = 500;
    const html = [
      `<base href="${scheme}://cdn.example/dir/">`,
      ...Array.from({ length: count }, (_, i) => preloadHint(`root${i}`, `/logo${i}`)),
      ...Array.from({ length: count }, (_, i) => preloadHint(`host${i}`, `//cdn.example/logo${i}`)),
      preloadHint('other', '//other.example/v'),
      preloadHint('other-kept', '//other.example/w'),
      deferredList('/logo0', `${scheme}://other.example/v`),
    ].join('');
    let parsedChars = 0;
    const RealURL = URL;
    vi.stubGlobal('URL', class extends RealURL {
      constructor(url: string | URL, base?: string | URL) {
        parsedChars += String(url).length + (base === undefined ? 0 : String(base).length);
        super(url, base);
      }
    });
    let result: Awaited<ReturnType<typeof ready>>;
    try {
      result = await ready('ws', 'reports/page.html', html);
    } finally {
      vi.unstubAllGlobals();
    }

    expect(hrefsKept(result.html, ['root0', 'host0', 'other', 'root1', 'host1', 'other-kept'])).toEqual({
      root0: false,
      host0: false,
      other: false,
      root1: true,
      host1: true,
      'other-kept': true,
    });
    // The base and the one source spelling the scheme out; 1,000 references
    // resolved against the scheme would be 1,000 times it.
    expect(parsedChars).toBeLessThan(3 * scheme.length + 100_000);
  });

  it('keeps unrelated relative candidates under a <base href> and drops ones naming a deferred file', async () => {
    seedFiles(files);
    const html = [
      '<base href="https://example.org/">',
      responsiveHint('unrelated', 'logo.png 1x, logo-2x.png 2x'),
      responsiveHint('local', 'clip.webm?v=1 1x'),
      responsiveHint('local-among', 'logo.png 1x, ./clip.webm 2x', 'logo.png'),
      deferredList(),
    ].join('');

    const deferred = await ready('ws', 'reports/page.html', html);

    expect(hintAttributes(deferred.html, 'unrelated')).toEqual(['imagesrcset', 'imagesizes']);
    expect(hintAttributes(deferred.html, 'local')).toEqual([]);
    expect(hintAttributes(deferred.html, 'local-among')).toEqual([]);

    const loaded = await ready('ws', 'reports/page.html', html, { includeOnDemandMedia: true });

    expect(hintAttributes(loaded.html, 'local')).toEqual(['imagesrcset', 'imagesizes']);
  });

  it('compares relative candidates under a <base href> with a mixed deferred list', async () => {
    seedFiles(files);
    const html = [
      '<base href="https://example.org/media/">',
      responsiveHint('unrelated', 'logo.png 1x'),
      responsiveHint('other-query', 'clip.mp4?v=2 1x'),
      responsiveHint('other-host', 'https://cdn.example/other.ogv 1x'),
      responsiveHint('remote', 'clip.mp4 1x'),
      responsiveHint('climbs', '../media/clip.mp4 1x'),
      responsiveHint('root', '/media/clip.mp4 1x'),
      responsiveHint('protocol', '//cdn.example/clip.ogv 1x'),
      responsiveHint('local', 'clip.webm 1x'),
      deferredList('https://example.org/media/clip.mp4', 'https://cdn.example/clip.ogv'),
    ].join('');
    const kept = ['unrelated', 'other-query', 'other-host'];
    const dropped = ['remote', 'climbs', 'root', 'protocol', 'local'];

    const deferred = await ready('ws', 'reports/page.html', html);

    for (const id of kept) expect(hintAttributes(deferred.html, id)).toEqual(['imagesrcset', 'imagesizes']);
    for (const id of dropped) expect(hintAttributes(deferred.html, id)).toEqual([]);
    expect(parse(deferred.html).querySelectorAll('.list source')).toHaveLength(0);
  });

  it('drops a relative candidate naming a deferred file when the page has no <base href>', async () => {
    seedFiles(files);
    const html = [
      responsiveHint('local', 'clip.webm 1x'),
      responsiveHint('local-href', 'a.png 1x, clip.webm 2x', 'b.png'),
      responsiveHint('other', 'logo.png 1x'),
      deferredList(),
    ].join('');

    const deferred = await ready('ws', 'reports/page.html', html);

    expect(hintAttributes(deferred.html, 'local')).toEqual([]);
    expect(hintAttributes(deferred.html, 'local-href')).toEqual([]);
    expect(hintAttributes(deferred.html, 'other')).toEqual(['imagesrcset', 'imagesizes']);
    expect(mockRead.mock.calls.map((c) => c[1])).not.toContain('reports/clip.webm');
  });

  it('compares a hint before or after the <base> as resolved against the fallback too', async () => {
    seedFiles(files);
    const parent = new URL(document.baseURI);
    expect(parent.protocol).toBe('http:');
    // Fetched as it's inserted, the early ones resolve against the http
    // fallback, not the https base that follows them; under a base-uri
    // policy the frame ignores the base, so the late one may too. Against
    // the fallback `//cdn.example:80/x` is http://cdn.example/x; against
    // the base it's https on port 80, which no upgrade fetches.
    const html = [
      preloadHint('early', '//cdn.example:80/late.webm'),
      responsiveHint('early-responsive', '//cdn.example:80/late.webm 1x'),
      '<base href="https://cdn.example/">',
      preloadHint('late', '//cdn.example:80/late.webm'),
      preloadHint('late-https', 'https://cdn.example/late.webm'),
      preloadHint('late-https-80', 'https://cdn.example:80/late.webm'),
      deferredList('http://cdn.example/late.webm'),
    ].join('');
    const ids = ['early', 'late', 'late-https', 'late-https-80'];

    const result = await ready('ws', 'reports/page.html', html);

    expect(hrefsKept(result.html, ids)).toEqual({ early: false, late: false, 'late-https': false, 'late-https-80': true });
    expect(hintAttributes(result.html, 'early-responsive')).toEqual([]);
    // Load media leaves every hint as written.
    const loaded = await ready('ws', 'reports/page.html', html, { includeOnDemandMedia: true });
    expect(Object.values(hrefsKept(loaded.html, ids))).toEqual(ids.map(() => true));
  });

  it('compares a deferred source before the <base> as resolved against the fallback too', async () => {
    seedFiles(files);
    const html = [
      '<body>',
      // http://cdn.example/early.webm against the fallback; https on port
      // 80 against the base.
      deferredList('//cdn.example:80/early.webm'),
      '<base href="https://cdn.example/">',
      preloadHint('fallback', 'http://cdn.example/early.webm'),
      preloadHint('base', 'https://cdn.example:80/early.webm'),
      preloadHint('other', 'http://cdn.example/other.webm'),
      '</body>',
    ].join('');

    const result = await ready('ws', 'reports/page.html', html);

    expect(hrefsKept(result.html, ['fallback', 'base', 'other'])).toEqual({ fallback: false, base: false, other: true });
  });

  it('treats a preload hint with several rel tokens like a plain one', async () => {
    seedFiles(files);
    const withHint = `<link rel="preload prefetch" as="video" href="clip.mp4" id="hint">${page}`;

    const deferred = await ready('ws', 'reports/page.html', withHint);

    expect(parse(deferred.html).getElementById('hint')!.hasAttribute('href')).toBe(false);
    expect(mockRead.mock.calls.map((c) => c[1])).not.toContain('reports/clip.mp4');

    const loaded = await ready('ws', 'reports/page.html', withHint, { includeOnDemandMedia: true });

    expect(parse(loaded.html).getElementById('hint')!.getAttribute('href')).toBe('data:video/mp4;base64,TVA0');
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

  // The href of each prefetch or modulepreload hint is one reference; a
  // hint that also preloads is counted once, by its pass.
  const fetchHints = (count: number) => [
    '<link rel="preload prefetch" as="video" href="https://cdn.example/a.mp4">', // 1
    '<link rel="modulepreload" href="m.js">', // 1
    '<link rel="prefetch">', // 0: no href
    '<video preload="none" src="clip.mp4"></video>', // 1
    '<link rel="prefetch" href="https://cdn.example/b.mp4">'.repeat(count),
  ].join('');

  it.each(modes)('counts $mode prefetch and modulepreload hints at the budget', async ({ includeOnDemandMedia }) => {
    seedFiles(files);

    const atLimit = await bundleHtmlForPreview('ws', 'reports/page.html', fetchHints(MAX_REFERENCES - 3), { includeOnDemandMedia });
    mockRead.mockClear();
    const pastLimit = await bundleHtmlForPreview('ws', 'reports/page.html', fetchHints(MAX_REFERENCES - 2), { includeOnDemandMedia });

    expect(atLimit).toMatchObject({ status: 'ready', onDemandMediaCount: includeOnDemandMedia ? 0 : 1 });
    expect(pastLimit).toEqual({ status: 'unavailable', error: expect.stringContaining('references to files') });
    expect(mockRead).not.toHaveBeenCalled();
  });

  // Every imagesrcset candidate of a preload hint is one reference, with or
  // without href, besides the hint's own pass when it has an href.
  const responsive = (count: number) => [
    `<link rel="preload" as="image" imagesrcset="${'logo.png 1x, '.repeat(count)}">`, // count
    '<link rel="preload" as="image" href="a.png" imagesrcset="b.png 1x, c.png 2x">', // 3
    '<video preload="none" src="clip.mp4"></video>', // 1
  ].join('');

  it.each(modes)('counts $mode imagesrcset candidates at the budget before any work', async ({ includeOnDemandMedia }) => {
    seedFiles(files);
    let constructed = 0;
    const RealURL = URL;
    vi.stubGlobal('URL', class extends RealURL {
      constructor(url: string | URL, base?: string | URL) {
        constructed += 1;
        super(url, base);
      }
    });
    let atLimit: Awaited<ReturnType<typeof bundleHtmlForPreview>>;
    let pastLimit: Awaited<ReturnType<typeof bundleHtmlForPreview>>;
    let constructedPast: number;
    try {
      atLimit = await bundleHtmlForPreview('ws', 'reports/page.html', responsive(MAX_REFERENCES - 4), { includeOnDemandMedia });
      constructed = 0;
      mockRead.mockClear();
      pastLimit = await bundleHtmlForPreview('ws', 'reports/page.html', responsive(MAX_REFERENCES - 3), { includeOnDemandMedia });
      constructedPast = constructed;
    } finally {
      vi.unstubAllGlobals();
    }

    expect(atLimit).toMatchObject({ status: 'ready', onDemandMediaCount: includeOnDemandMedia ? 0 : 1 });
    expect(pastLimit).toEqual({ status: 'unavailable', error: expect.stringContaining('references to files') });
    // Stopped in the count, before any candidate is compared (one URL each)
    // or a file is read.
    expect(constructedPast).toBeLessThan(100);
    expect(mockRead).not.toHaveBeenCalled();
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
  const cases = spellings.flatMap(([name, spelling]) => [
    { name: `source ${name}, preload hint unspaced`, source: spelling, hint: 'clip.mp4', rel: 'preload' },
    { name: `source unspaced, preload hint ${name}`, source: 'clip.mp4', hint: spelling, rel: 'preload' },
    { name: `source ${name}, prefetch hint ${name}`, source: spelling, hint: spelling, rel: 'prefetch' },
  ]);
  const files = { 'reports/clip.mp4': { mime: 'video/mp4', base64: 'TVA0' } };
  const pageWith = (source: string, hint: string, rel: string) => [
    `<link rel="${rel}" as="video" href="${hint}" id="hint">`,
    `<video id="v" preload="none" controls><source src="${source}" type="video/mp4"><source src="${fallback}"></video>`,
  ].join('');

  it.each(cases)('$name: reads nothing before Load media', async ({ source, hint, rel }) => {
    seedFiles(files);

    const result = await ready('ws', 'reports/page.html', pageWith(source, hint, rel));

    const doc = parse(result.html);
    expect(mockRead).not.toHaveBeenCalled();
    expect(doc.querySelectorAll('#v source')).toHaveLength(0);
    expect(doc.getElementById('hint')!.hasAttribute('href')).toBe(false);
    expect(result.html).not.toContain(fallback);
    expect(result.html).not.toContain('data:video/mp4');
    expect(result.onDemandMediaCount).toBe(1);
  });

  it.each(cases)('$name: embeds the local source first on Load media', async ({ source, hint, rel }) => {
    seedFiles(files);

    const result = await ready('ws', 'reports/page.html', pageWith(source, hint, rel), { includeOnDemandMedia: true });

    const doc = parse(result.html);
    expect([...doc.querySelectorAll('#v source')].map((s) => s.getAttribute('src')))
      .toEqual(['data:video/mp4;base64,TVA0', fallback]);
    // A preload hint is embedded; a prefetch hint is never rewritten.
    expect(doc.getElementById('hint')!.getAttribute('href'))
      .toBe(rel === 'preload' ? 'data:video/mp4;base64,TVA0' : hint);
    expect(new Set(requested())).toEqual(new Set(['reports/clip.mp4']));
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

  it('leaves a spaced remote URL and an unrelated hint as written', async () => {
    seedFiles(files);
    const page = [
      '<link rel="preload" as="image" href="https://cdn.example/other.png" id="other">',
      `<video id="v" preload="none"><source src=" clip.mp4 "><source src=" ${fallback} "></video>`,
      `<img id="remote" src=" https://cdn.example/a.png ">`,
    ].join('');

    const result = await ready('ws', 'reports/page.html', page);

    const doc = parse(result.html);
    expect(mockRead).not.toHaveBeenCalled();
    expect(doc.getElementById('other')!.getAttribute('href')).toBe('https://cdn.example/other.png');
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
  const cases = setups.flatMap((setup) => [
    { ...setup, source: 'my%20clip.mp4', hint: 'my clip.mp4', rel: 'preload' },
    { ...setup, source: 'my clip.mp4', hint: 'my%20clip.mp4', rel: 'preload' },
    { ...setup, source: 'my%20clip.mp4', hint: 'my clip.mp4', rel: 'prefetch' },
    { ...setup, source: 'my clip.mp4', hint: 'my%20clip.mp4', rel: 'prefetch' },
  ]);
  const pageWith = (source: string, hint: string, rel: string) => [
    `<link rel="${rel}" as="video" href="${hint}" id="hint">`,
    `<video id="v" preload="none" controls><source src="${source}" type="video/mp4"><source src="${fallback}"></video>`,
  ].join('');

  it.each(cases)('source $source, $rel hint $hint, $files: reads nothing before Load media', async ({ table, source, hint, rel }) => {
    seedFiles(table);

    const result = await ready('ws', 'reports/page.html', pageWith(source, hint, rel));

    const doc = parse(result.html);
    expect(mockRead).not.toHaveBeenCalled();
    expect(doc.querySelectorAll('#v source')).toHaveLength(0);
    expect(doc.getElementById('hint')!.hasAttribute('href')).toBe(false);
    expect(result.html).not.toContain(fallback);
    expect(result.onDemandMediaCount).toBe(1);
  });

  it.each(cases)('source $source, $rel hint $hint, $files: embeds the spaced file first on Load media', async ({ table, source, hint, rel }) => {
    seedFiles(table);

    const result = await ready('ws', 'reports/page.html', pageWith(source, hint, rel), { includeOnDemandMedia: true });

    const doc = parse(result.html);
    expect([...doc.querySelectorAll('#v source')].map((s) => s.getAttribute('src')))
      .toEqual(['data:video/mp4;base64,U1BD', fallback]);
    // A preload hint is embedded; a prefetch hint is never rewritten.
    expect(doc.getElementById('hint')!.getAttribute('href'))
      .toBe(rel === 'preload' ? 'data:video/mp4;base64,U1BD' : hint);
    expect(requested()).toEqual(['reports/my clip.mp4']);
    expect(result.failedPaths).toEqual([]);
  });

  it('defers only the literal file for a %2520 source, and keeps a hint for the spaced one', async () => {
    seedFiles(setups[1]!.table);

    const html = pageWith('my%2520clip.mp4', 'my%20clip.mp4', 'preload');
    const result = await ready('ws', 'reports/page.html', html);
    const loaded = await ready('ws', 'reports/page.html', html, { includeOnDemandMedia: true });

    expect(parse(result.html).getElementById('hint')!.getAttribute('href')).toBe('data:video/mp4;base64,U1BD');
    expect(parse(result.html).querySelectorAll('#v source')).toHaveLength(0);
    expect([...parse(loaded.html).querySelectorAll('#v source')].map((s) => s.getAttribute('src')))
      .toEqual(['data:video/mp4;base64,UENU', fallback]);
    expect(requested().filter((path) => path === 'reports/my%20clip.mp4')).toHaveLength(1);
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

  describe('hints an http upgrade may fetch', () => {
    // An upgrade-insecure-requests policy, the page's or one the frame
    // inherits, or a browser's mixed-content upgrade fetches http: as
    // https:, port 80 as 443 and other ports kept. A hint is dropped when
    // either side may become the other, with or without a policy written.
    const policy = '<meta http-equiv="Content-Security-Policy" content="upgrade-insecure-requests">';
    const files = { 'reports/tiny.mp4': { mime: 'video/mp4', base64: 'VElOWQ==' } };
    const page = (withPolicy: boolean, hint: string, movie: string) =>
      `${withPolicy ? policy : ''}${hint}<h1>t</h1><video preload="none"><source src="tiny.mp4"><source src="${movie}"></video>`;
    const hintKept = (html: string) => parse(html).querySelector('link')!.hasAttribute('href');

    it.each([
      // The QA pages, as written there.
      { name: 'an http fetch preload, an https source', hint: '<link rel="preload" as="fetch" href="http://asset.test/upgrade.mp4">', movie: 'https://asset.test/upgrade.mp4', kept: false },
      { name: 'a CORS http fetch preload', hint: '<link crossorigin=anonymous rel="preload" as="fetch" href="http://asset.test/cors.mp4">', movie: 'https://asset.test/cors.mp4', kept: false },
      { name: 'an http image preload', hint: '<link rel="preload" as="image" href="http://asset.test/image.mp4">', movie: 'https://asset.test/image.mp4', kept: false },
      { name: 'an https preload of the source', hint: '<link rel="preload" as="fetch" href="https://asset.test/direct.mp4">', movie: 'https://asset.test/direct.mp4', kept: false },
      { name: 'an http preload of another query', hint: '<link rel="preload" as="fetch" href="http://asset.test/other.mp4">', movie: 'https://asset.test/other.mp4?unrelated', kept: true },
      { name: 'an https preload of another query', hint: '<link rel="preload" as="fetch" href="https://asset.test/secure.mp4">', movie: 'https://asset.test/secure.mp4?unrelated', kept: true },
      // The reverse: an https hint fetches what an upgraded http source would.
      { name: 'an https preload, an http source', hint: '<link rel="preload" as="fetch" href="https://asset.test/r.mp4">', movie: 'http://asset.test/r.mp4', kept: false },
      { name: 'an https prefetch, an http source', hint: '<link rel="prefetch" href="https://asset.test/r.mp4">', movie: 'http://asset.test/r.mp4', kept: false },
      { name: 'an http modulepreload, an https source', hint: '<link rel="modulepreload" href="http://asset.test/m.mp4">', movie: 'https://asset.test/m.mp4', kept: false },
      { name: 'an http image candidate, an https source', hint: '<link rel="preload" as="image" imagesrcset="http://asset.test/i.mp4 1x" href="https://asset.test/kept.png">', movie: 'https://asset.test/i.mp4', kept: false },
      // Ports: 80 becomes 443; any other port is kept.
      { name: 'an http preload on port 80', hint: '<link rel="preload" as="fetch" href="http://asset.test:80/p.mp4">', movie: 'https://asset.test/p.mp4', kept: false },
      { name: 'an http preload on port 443', hint: '<link rel="preload" as="fetch" href="http://asset.test:443/p.mp4">', movie: 'https://asset.test/p.mp4', kept: false },
      { name: 'an http preload on port 8443, the source too', hint: '<link rel="preload" as="fetch" href="http://asset.test:8443/p.mp4">', movie: 'https://asset.test:8443/p.mp4', kept: false },
      { name: 'an http preload on port 8443, the source on 443', hint: '<link rel="preload" as="fetch" href="http://asset.test:8443/p.mp4">', movie: 'https://asset.test/p.mp4', kept: true },
      { name: 'an https preload on port 80, an http source', hint: '<link rel="preload" as="fetch" href="https://asset.test:80/p.mp4">', movie: 'http://asset.test/p.mp4', kept: true },
      { name: 'an http preload of another host', hint: '<link rel="preload" as="fetch" href="http://other.test/upgrade.mp4">', movie: 'https://asset.test/upgrade.mp4', kept: true },
    ])('$name: kept $kept, policy or not, and every hint back on Load media', async ({ hint, movie, kept }) => {
      seedFiles(files);
      for (const withPolicy of [true, false]) {
        mockRead.mockClear();
        const result = await ready('ws', 'reports/page.html', page(withPolicy, hint, movie));

        expect(hintKept(result.html)).toBe(kept);
        expect(parse(result.html).querySelectorAll('source')).toHaveLength(0);
        expect(mockRead).not.toHaveBeenCalled();
        expect(result.onDemandMediaCount).toBe(1);

        const loaded = await ready('ws', 'reports/page.html', page(withPolicy, hint, movie), { includeOnDemandMedia: true });
        const doc = parse(loaded.html);
        expect(doc.querySelector('link')!.outerHTML).toBe(parse(hint).querySelector('link')!.outerHTML);
        expect([...doc.querySelectorAll('source')].map((s) => s.getAttribute('src'))).toEqual(['data:video/mp4;base64,VElOWQ==', movie]);
      }
    });

    it('drops an https hint for an http source resolved against an http <base>, and keeps others', async () => {
      seedFiles(files);
      const html = [
        policy,
        '<base href="http://asset.test/media/">',
        '<link rel="preload" as="fetch" id="root" href="https://asset.test/x.mp4">',
        '<link rel="preload" as="fetch" id="port" href="https://asset.test:80/x.mp4">',
        '<link rel="preload" as="fetch" id="other" href="https://asset.test/y.mp4">',
        '<video preload="none"><source src="tiny.mp4"><source src="/x.mp4"></video>',
      ].join('');

      const result = await ready('ws', 'reports/page.html', html);

      const doc = parse(result.html);
      expect(['root', 'port', 'other'].map((id) => doc.getElementById(id)!.hasAttribute('href'))).toEqual([false, true, true]);
    });
  });

  describe('hints under a base-uri policy', () => {
    // The frame ignores a <base> under `base-uri 'none'`, the page's own or
    // one it inherits, so a hint may resolve against the app's address.
    const app = new URL(document.baseURI).origin;
    const pageWith = (csp: boolean) => [
      csp ? `<meta http-equiv="Content-Security-Policy" content="base-uri 'none'">` : '',
      '<base href="https://cdn.example/sub/">',
      '<link rel="preload" as="fetch" id="fallback-match" href="/blocked.bin">',
      '<link rel="prefetch" id="fallback-prefetch" href="/blocked.bin">',
      `<link rel="preload" as="fetch" id="absolute" href="${app}/blocked.bin">`,
      '<link rel="preload" as="fetch" id="base-only" href="https://cdn.example/blocked.bin">',
      '<link rel="preload" as="fetch" id="other" href="/other.bin">',
      `<video preload="none"><source src="clip.mp4"><source src="${app}/blocked.bin"></video>`,
    ].join('');
    const ids = ['fallback-match', 'fallback-prefetch', 'absolute', 'base-only', 'other'];
    const keptHrefs = (html: string) => {
      const doc = parse(html);
      return Object.fromEntries(ids.map((id) => [id, doc.getElementById(id)!.hasAttribute('href')]));
    };

    it.each([true, false])('drops a hint whose fallback resolution is deferred media, policy written: %s', async (csp) => {
      seedFiles({ 'reports/clip.mp4': { mime: 'video/mp4', base64: 'TVA0' } });

      const result = await ready('ws', 'reports/page.html', pageWith(csp));

      expect(mockRead).not.toHaveBeenCalled();
      expect(keptHrefs(result.html)).toEqual({
        'fallback-match': false,
        'fallback-prefetch': false,
        absolute: false,
        'base-only': true,
        other: true,
      });
      expect(result.html).not.toContain(`${app}/blocked.bin`);
      const loaded = await ready('ws', 'reports/page.html', pageWith(csp), { includeOnDemandMedia: true });
      expect(Object.values(keptHrefs(loaded.html))).toEqual(ids.map(() => true));
    });

    it('drops a hint for a relative remote source under either base', async () => {
      seedFiles({ 'reports/clip.mp4': { mime: 'video/mp4', base64: 'TVA0' } });
      const html = [
        `<meta http-equiv="Content-Security-Policy" content="base-uri 'none'">`,
        '<base href="https://cdn.example/sub/">',
        `<link rel="preload" as="fetch" id="on-app" href="${app}/d.bin">`,
        '<link rel="preload" as="fetch" id="on-base" href="https://cdn.example/d.bin">',
        '<link rel="preload" as="fetch" id="elsewhere" href="https://other.example/d.bin">',
        '<video preload="none"><source src="clip.mp4"><source src="/d.bin"></video>',
      ].join('');

      const result = await ready('ws', 'reports/page.html', html);

      const doc = parse(result.html);
      expect(['on-app', 'on-base', 'elsewhere'].map((id) => doc.getElementById(id)!.hasAttribute('href')))
        .toEqual([false, false, true]);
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
