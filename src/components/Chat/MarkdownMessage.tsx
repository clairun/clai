import React, { createContext, memo, useContext, useMemo } from 'react';
import ReactMarkdown, { defaultUrlTransform, type Components, type Options, type UrlTransform } from 'react-markdown';
import remarkGfm from 'remark-gfm';
import CodeBlock from './CodeBlock';
import MermaidDiagram from './MermaidDiagram';
import VegaChart, { isVegaLiteSpecPath } from './VegaChart';
import WorkspaceImage from './WorkspaceImage';
import {
  isBareFileLineHref,
  resolveActivatedFileLink,
  resolveWorkspaceFileLink,
  useWorkspaceFileLocation,
} from './WorkspaceFileContext';
import { isWorkspaceRelativeHref } from '../../utils/htmlBundle';
import styles from './MarkdownMessage.module.css';

interface MarkdownMessageProps {
  content: string;
  // Used by mermaid and vega-lite blocks to defer/debounce rendering while
  // content is still arriving; all other elements render the same
  // regardless of streaming state.
  isStreaming?: boolean;
  // Draws external images, which requests their address. Without it, as for
  // every message, they are links.
  loadExternalImages?: boolean;
  // Renderers that replace the defaults for some elements. Pass a stable
  // object: a new one re-renders the whole block.
  components?: Components;
  // Transforms of the rendered tree, as `components`: a stable list.
  rehypePlugins?: Options['rehypePlugins'];
}

// Memoized remark plugins array to prevent recreation
const remarkPlugins = [remarkGfm];

// `![title](charts/q3.vl.json)` embeds a Vega-Lite spec file as a live chart
// and `![shot](screens/1.png)` a workspace image, both resolved relative to
// the enclosing document (see WorkspaceFileContext). An external image is a
// link unless `loadExternalImages` is set.
const isVegaLiteSpecLink = (src: string | undefined): src is string =>
  !!src && isWorkspaceRelativeHref(src) && isVegaLiteSpecPath(src);

// Minimal structural view of the hast node react-markdown hands to
// component renderers; enough to inspect a paragraph's children.
interface HastNodeLike {
  type: string;
  tagName?: string;
  value?: string;
  properties?: Record<string, unknown>;
  children?: HastNodeLike[];
}

// Markdown puts every image inside a <p>, but a chart renders as a block
// (<div>), which is not valid inside <p>. Paragraphs containing a chart link
// (at any depth — it may sit inside a link or emphasis) are rendered as a
// <div> with the paragraph styling instead.
const containsChartLink = (node: HastNodeLike | undefined): boolean =>
  (node?.children ?? []).some(
    (child) =>
      (child.type === 'element' &&
        child.tagName === 'img' &&
        isVegaLiteSpecLink(typeof child.properties?.src === 'string' ? child.properties.src : undefined)) ||
      containsChartLink(child),
  );

// Whether a link wraps an image. The image is a zoom button whose loading
// and error states and zoom overlay all sit inside the link, so such a link
// never takes the activation route, whatever part of it is clicked or
// activated by keyboard.
const containsImage = (node: HastNodeLike | undefined): boolean =>
  (node?.children ?? []).some(
    (child) => (child.type === 'element' && child.tagName === 'img') || containsImage(child),
  );

const ExternalLink = ({ href, children }: { href?: string; children: React.ReactNode }) => (
  <a href={href} className={styles.link} target="_blank" rel="noopener noreferrer">
    {children}
  </a>
);

const InsideLink = createContext(false);

/**
 * An external image as a link, so that displaying it requests nothing. Only
 * its text inside another link, or when the sanitizer dropped its address.
 */
export const ExternalImageLink = ({ src, alt }: { src?: string; alt?: string }) => {
  const insideLink = useContext(InsideLink);
  const text = alt?.trim() ? alt : src;
  return src && !insideLink ? <ExternalLink href={src}>{text}</ExternalLink> : <>{text}</>;
};

const preventRepeatedEnter = (event: React.KeyboardEvent) => {
  if (event.key === 'Enter' && event.repeat) event.preventDefault();
};

// A link to a workspace file opens it in the app's preview panel, or, where
// the location provides `activateFile` (the workspace chat) and the link wraps
// no image, through that route, which may hand the file to the OS default
// app. It must never reach the WebView, which would resolve it against the
// app origin. Without an opener (no workspace UI around) it renders as plain
// text.
const WorkspaceLink = ({
  href,
  wrapsImage,
  children,
}: {
  href: string;
  wrapsImage: boolean;
  children: React.ReactNode;
}) => {
  const location = useWorkspaceFileLocation();
  const activateFile = wrapsImage ? undefined : location?.activateFile;
  const previewFile = location?.openFile;
  const { path, line, absolute } = activateFile
    ? resolveActivatedFileLink(location, href)
    : resolveWorkspaceFileLink(location, href);
  // A bare `plot.png:2` reaches here only through chat's URL transform, and
  // is a file link only where it is activated.
  const bareFileLine = isBareFileLineHref(href);
  if (!(activateFile ?? previewFile) || !path || (bareFileLine && !activateFile)) {
    return <span title={href}>{children}</span>;
  }
  return (
    <a
      // As written, a bare `plot.png:2` is a URL with the scheme `plot.png`;
      // anything that navigates the element must see a relative path.
      href={bareFileLine ? `./${href}` : href}
      className={styles.link}
      title={path}
      onClick={(event) => {
        // React bubbles events out of portals (an image's zoom overlay) along
        // the component tree; they are not clicks on this link.
        if (!(event.target instanceof Node && event.currentTarget.contains(event.target))) return;
        event.preventDefault();
        if (activateFile) {
          // The later clicks of a double click are not new activations: the
          // first one's open may already have finished. Keyboard activation
          // reports 0.
          if (event.detail <= 1) activateFile({ path, line, href, absolute });
          return;
        }
        if (line) previewFile?.(path, line);
        else previewFile?.(path);
      }}
      onAuxClick={(event) => event.preventDefault()}
      // A held Enter repeats its keydown, and the browser clicks the link on
      // each one: once an open settled, every repeat would open the file
      // again. A press is one activation, so the repeats do nothing.
      onKeyDown={activateFile ? preventRepeatedEnter : undefined}
    >
      {children}
    </a>
  );
};

/**
 * MarkdownMessage Component
 *
 * Renders markdown text with support for:
 * - GitHub Flavored Markdown (tables, strikethrough, task lists, etc.)
 * - Code blocks with syntax highlighting
 * - Mermaid diagrams and Vega-Lite charts (fenced blocks / `.vl.json` links)
 * - Inline code
 * - Links, bold, italic, lists
 * - Streaming cursor for real-time text
 *
 * Props:
 * - content: The markdown text to render
 * - isStreaming: Whether the message is currently being streamed
 *
 * Performance: Memoized to prevent re-renders when content hasn't changed.
 * The components object is also memoized to prevent ReactMarkdown from
 * re-processing on every render.
 */
const useMarkdownComponents = (isStreaming: boolean, loadExternalImages: boolean, overrides?: Components): Components =>
  useMemo<Components>(() => ({
    code: ({ className, children, ...props }) => {
      // react-markdown v10 no longer tells inline and block code apart. Block
      // code (fenced or indented) always ends in a newline; inline code never
      // does, since CommonMark turns its line endings into spaces.
      const isInline = !className && !String(children).endsWith('\n');
      // `[\w-]+`: fence languages like `vega-lite` carry a hyphen.
      const match = /language-([\w-]+)/.exec(className || '');
      const language = match ? match[1] : '';

      if (isInline) {
        return (
          <code className={styles.inlineCode} {...props}>
            {children}
          </code>
        );
      }

      // Mermaid blocks render as diagrams (with raw-source fallback
      // while streaming or on parse errors).
      if (language === 'mermaid') {
        return (
          <MermaidDiagram
            code={String(children).replace(/\n$/, '')}
            isStreaming={isStreaming}
          />
        );
      }

      // Vega-Lite blocks render as charts, with the same streaming/error
      // fallbacks as mermaid.
      if (language === 'vega-lite') {
        return (
          <VegaChart
            source={String(children).replace(/\n$/, '')}
            isStreaming={isStreaming}
          />
        );
      }

      return <CodeBlock code={String(children).replace(/\n$/, '')} language={language} />;
    },
    p: ({ children, node }) =>
      containsChartLink(node) ? (
        <div className={styles.paragraph}>{children}</div>
      ) : (
        <p className={styles.paragraph}>{children}</p>
      ),
    h1: ({ children }) => <h1 className={styles.heading1}>{children}</h1>,
    h2: ({ children }) => <h2 className={styles.heading2}>{children}</h2>,
    h3: ({ children }) => <h3 className={styles.heading3}>{children}</h3>,
    h4: ({ children }) => <h4 className={styles.heading4}>{children}</h4>,
    h5: ({ children }) => <h5 className={styles.heading5}>{children}</h5>,
    h6: ({ children }) => <h6 className={styles.heading6}>{children}</h6>,
    ul: ({ children }) => <ul className={styles.unorderedList}>{children}</ul>,
    ol: ({ children }) => <ol className={styles.orderedList}>{children}</ol>,
    li: ({ children }) => <li className={styles.listItem}>{children}</li>,
    blockquote: ({ children }) => <blockquote className={styles.blockquote}>{children}</blockquote>,
    img: ({ src, alt, title }) => {
      const source = typeof src === 'string' ? src : undefined;
      if (isVegaLiteSpecLink(source)) {
        return <VegaChart specPath={source} />;
      }
      if (source && isWorkspaceRelativeHref(source)) {
        return <WorkspaceImage path={source} alt={alt} title={title} />;
      }
      if (!loadExternalImages) return <ExternalImageLink src={source} alt={alt} />;
      return <img className={styles.image} src={source} alt={alt} title={title} />;
    },
    a: ({ href, children, node }) => {
      if (containsChartLink(node)) return <>{children}</>;
      const label = <InsideLink.Provider value={true}>{children}</InsideLink.Provider>;
      if (href && (isWorkspaceRelativeHref(href) || isBareFileLineHref(href))) {
        return (
          <WorkspaceLink href={href} wrapsImage={containsImage(node)}>
            {label}
          </WorkspaceLink>
        );
      }
      return <ExternalLink href={href}>{label}</ExternalLink>;
    },
    table: ({ children }) => (
      <div className={styles.tableWrapper}>
        <table className={styles.table}>{children}</table>
      </div>
    ),
    thead: ({ children }) => <thead className={styles.tableHead}>{children}</thead>,
    tbody: ({ children }) => <tbody className={styles.tableBody}>{children}</tbody>,
    tr: ({ children }) => <tr className={styles.tableRow}>{children}</tr>,
    th: ({ children }) => <th className={styles.tableHeader}>{children}</th>,
    td: ({ children }) => <td className={styles.tableCell}>{children}</td>,
    strong: ({ children }) => <strong className={styles.bold}>{children}</strong>,
    em: ({ children }) => <em className={styles.italic}>{children}</em>,
    del: ({ children }) => <del className={styles.strikethrough}>{children}</del>,
    hr: () => <hr className={styles.horizontalRule} />,
    ...overrides,
  }), [isStreaming, loadExternalImages, overrides]); // styles object is stable; isStreaming feeds mermaid/vega-lite blocks

// The default sanitizing, except that a link whose whole target is a bare
// file name and line (`plot.png:2`) survives where chat activation can open
// it; the default reads the name as an unknown scheme and drops it. Every
// other target, images included, is sanitized as usual.
const chatUrlTransform: UrlTransform = (value, key, node) => {
  const safe = defaultUrlTransform(value);
  if (safe || key !== 'href' || node.tagName !== 'a' || !isBareFileLineHref(value)) return safe;
  return value;
};

export const MarkdownBlock = memo(({ content, isStreaming = false, loadExternalImages = false, components: overrides, rehypePlugins }: MarkdownMessageProps) => {
  const components = useMarkdownComponents(isStreaming, loadExternalImages, overrides);
  const activates = !!useWorkspaceFileLocation()?.activateFile;

  return (
    <ReactMarkdown
      remarkPlugins={remarkPlugins}
      rehypePlugins={rehypePlugins}
      components={components}
      urlTransform={activates ? chatUrlTransform : defaultUrlTransform}
    >
      {content}
    </ReactMarkdown>
  );
});

MarkdownBlock.displayName = 'MarkdownBlock';

const MarkdownMessage = memo(({ content, isStreaming = false, loadExternalImages, components }: MarkdownMessageProps) => {
  return (
    <div className={styles.markdownContainer}>
      <MarkdownBlock
        content={content}
        isStreaming={isStreaming}
        loadExternalImages={loadExternalImages}
        components={components}
      />
    </div>
  );
});

export default MarkdownMessage;
