import { guessLang } from '../components/AssistantChat/toolDisplay';

export interface Quote {
  /** The selected text, as Copy gives it. */
  text: string;
  /** Workspace path of the document it comes from; none for a conversation. */
  source?: string;
  /** Taken from a source view: quoted as a code block. */
  isCode?: boolean;
  /** Line of the file `text` starts on, when the view shows the file's own lines. */
  firstLine?: number;
}

export const MAX_QUOTE_CHARS = 10_000;

const countNewlines = (text: string): number => text.split('\n').length - 1;

const formatQuote = ({ text, source, isCode = false, firstLine }: Quote): string => {
  const trimmed = text.replace(/\r/g, '').trimEnd();
  // Only whole blank lines go: the first line keeps its indentation.
  const body = trimmed.replace(/^\s*\n/, '');

  let from = '';
  if (source) {
    let lines = '';
    if (firstLine !== undefined) {
      const first = firstLine + countNewlines(trimmed) - countNewlines(body);
      const last = first + countNewlines(body);
      lines = first === last ? `, line ${first}` : `, lines ${first}-${last}`;
    }
    // A file name may hold line breaks: a second line could open a fence of its own.
    // `![` would draw an image in place of the name.
    const name = source.replace(/[\r\n]+/g, ' ').replaceAll('![', '!\\[');
    from = `From ${name}${lines}:\n`;
  }

  // The cut must not leave half of a surrogate pair: such a message fails to send.
  const passage =
    body.length > MAX_QUOTE_CHARS
      ? `${body.slice(0, MAX_QUOTE_CHARS).replace(/[\uD800-\uDBFF]$/, '')}\n[…]`
      : body;
  if (!isCode) return `${from}${passage.split('\n').map((line) => `> ${line}`).join('\n')}\n\n`;

  // Longer than any run of backticks inside, which would otherwise close it.
  const runs = (passage.match(/`+/g) ?? []).map((run) => run.length);
  const fence = '`'.repeat(Math.max(2, ...runs) + 1);
  return `${from}${fence}${guessLang(source)}\n${passage}\n${fence}\n\n`;
};

/** Adds the quote after the draft, one blank line apart, ready for the reply under it. */
export const appendQuote = (draft: string, quote: Quote): string => {
  let gap = '\n\n';
  if (draft === '' || draft.endsWith('\n\n')) gap = '';
  else if (draft.endsWith('\n')) gap = '\n';
  return `${draft}${gap}${formatQuote(quote)}`;
};
