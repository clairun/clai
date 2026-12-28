import { describe, expect, it } from 'vitest';
import { appendQuote } from './quote';

describe('appendQuote', () => {
  it('quotes every line, blank ones included, and leaves one blank line for the reply', () => {
    expect(appendQuote('', { text: 'one\n\ntwo' })).toBe('> one\n> \n> two\n\n');
  });

  it.each([
    ['no newline', 'my reply', '\n\n'],
    ['one newline', 'my reply\n', '\n'],
    ['a blank line', '  my reply\n\n', ''],
  ])('keeps a draft that ends with %s and adds the quote one blank line below', (_, draft, gap) => {
    expect(appendQuote(draft, { text: 'next' })).toBe(`${draft}${gap}> next\n\n`);
  });

  it('names the document above the quote', () => {
    expect(appendQuote('', { text: 'a\nb', source: 'reports/r.md' })).toBe('From reports/r.md:\n> a\n> b\n\n');
  });

  it('keeps a file name with line breaks on the header line, where it cannot open a fence', () => {
    const quote = { text: 'a', source: 'x\r\n```vega-lite .rs' };
    expect(appendQuote('', quote)).toBe('From x ```vega-lite .rs:\n> a\n\n');
    expect(appendQuote('', { ...quote, isCode: true })).toBe('From x ```vega-lite .rs:\n```rust\na\n```\n\n');
  });

  it('keeps image markup in a file name as text, and its language', () => {
    expect(appendQuote('', { text: 'a', source: '![a](b.png).rs', isCode: true })).toBe(
      'From !\\[a](b.png).rs:\n```rust\na\n```\n\n'
    );
  });

  it('drops the blank lines around the passage and Windows line ends', () => {
    expect(appendQuote('', { text: '\n \n  a\r\nb\r\n\n' })).toBe('>   a\n> b\n\n');
  });

  it('cuts a passage over 10,000 characters, never inside an emoji', () => {
    expect(appendQuote('', { text: 'x'.repeat(10_000) })).toBe(`> ${'x'.repeat(10_000)}\n\n`);
    expect(appendQuote('', { text: 'x'.repeat(10_001) })).toBe(`> ${'x'.repeat(10_000)}\n> […]\n\n`);
    expect(appendQuote('', { text: `${'x'.repeat(9_999)}😀` })).toBe(`> ${'x'.repeat(9_999)}\n> […]\n\n`);
  });

  const code = (text: string, firstLine?: number) =>
    appendQuote('', { text, source: 'main.rs', isCode: true, firstLine });

  it('fences code, keeps its indentation and names its lines', () => {
    expect(code('    let x = 1;\n    let y = 2;', 42)).toBe(
      'From main.rs, lines 42-43:\n```rust\n    let x = 1;\n    let y = 2;\n```\n\n'
    );
  });

  it('leaves the fence plain when the extension is unknown', () => {
    expect(appendQuote('', { text: 'a', source: 'notes.xyz', isCode: true })).toBe('From notes.xyz:\n```\na\n```\n\n');
  });

  it.each([
    ['one line', 'a', 'line 7'],
    ['a line with its line end, as a triple click takes', 'a\n', 'line 7'],
    ['leading blank lines, which are dropped', '\n  \n  a\nb', 'lines 9-10'],
    ['trailing blank lines, which are dropped', 'a\nb\n\n', 'lines 7-8'],
    ['Windows line ends', 'a\r\nb\r\n', 'lines 7-8'],
  ])('counts lines of %s', (_, text, label) => {
    expect(code(text, 7)).toMatch(`From main.rs, ${label}:\n`);
  });

  it('leaves the lines out when they are not known', () => {
    expect(code('{')).toBe('From main.rs:\n```rust\n{\n```\n\n');
  });

  it('uses a fence longer than any run of backticks inside', () => {
    expect(code('````md\n```\n````')).toContain(':\n`````rust\n````md\n```\n````\n`````\n');
  });

  it('marks a cut inside the fence and still names every selected line', () => {
    expect(code(`${'x'.repeat(10_000)}\nend`, 1)).toBe(
      `From main.rs, lines 1-2:\n\`\`\`rust\n${'x'.repeat(10_000)}\n[…]\n\`\`\`\n\n`
    );
  });
});
