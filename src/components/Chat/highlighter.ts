import { Prism as SyntaxHighlighter } from 'react-syntax-highlighter';
import { refractor } from 'refractor/all';
import { createTokenizer, markdownProbes, type PrismCore } from './prismTokenizer';

// react-syntax-highlighter's Prism build highlights through this refractor
// instance, whose prototype is the Prism object that owns `tokenize`.
const prism = Object.getPrototypeOf(refractor) as PrismCore;
prism.tokenize = createTokenizer(prism, markdownProbes(prism));

export { SyntaxHighlighter };
