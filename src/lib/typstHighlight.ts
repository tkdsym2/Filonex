/**
 * Small Typst tokenizer for the note editor's syntax highlighting.
 *
 * Follows Typst's three modes (markup / code / math) closely enough to color
 * source while it is being typed; it never fails on incomplete input. Filonex
 * graph references (`{@cite}`, `{{@image_1}}`, `"@image_1"`) get their own kind.
 */
export type TypstTokenKind =
  | "text"
  | "comment"
  | "heading"
  | "strong"
  | "emph"
  | "marker"
  | "escape"
  | "link"
  | "raw"
  | "math"
  | "label"
  | "graphRef"
  | "keyword"
  | "func"
  | "param"
  | "string"
  | "number"
  | "constant"
  | "punct";

export interface TypstToken {
  kind: TypstTokenKind;
  text: string;
}

const KEYWORDS = new Set([
  "let", "set", "show", "import", "include", "if", "else", "for", "in", "while", "break",
  "continue", "return", "context", "as", "and", "or", "not",
]);
/** Keywords after `#` whose statement runs to the end of the line. */
const LINE_KEYWORDS = new Set(["let", "set", "show", "import", "include", "return", "break", "continue"]);
const BLOCK_KEYWORDS = new Set(["if", "for", "while"]);
const CONSTANTS = new Set(["none", "auto", "true", "false"]);

const GRAPH_REF = /\{{1,2}@[^}\n]+\}{1,2}/y;
const LINK = /https?:\/\/[^\s\[\]<>"]+/y;
const LABEL = /<[\p{L}\p{N}_\-.:]+>/uy;
const REF = /@[\p{L}\p{N}_](?:[\p{L}\p{N}_\-.:]*[\p{L}\p{N}_\-])?/uy;
const IDENT = /[\p{L}_][\p{L}\p{N}_-]*/uy;
const NUMBER = /\d+(?:\.\d+)?(?:e[+-]?\d+)?(?:%|[a-z]+)?/y;
const ESCAPE = /\\(?:u\{[0-9a-fA-F]*\}|[^\s])/uy;
const HEADING = /=+(?=[ \t])/y;
const LIST_MARKER = /(?:[-+/]|\d+\.)(?=[ \t])/y;
const MATH_WORD = /\p{L}{2,}/uy;
/** Letters that make `*` / `_` part of a word. Like Typst, CJK does not count. */
const WORD_CHAR = /(?![\p{Script=Han}\p{Script=Hiragana}\p{Script=Katakana}\p{Script=Hangul}])[\p{L}\p{N}]/u;

class Lexer {
  private i = 0;
  readonly tokens: TypstToken[] = [];

  constructor(private readonly src: string) {}

  run(): TypstToken[] {
    this.markup(false);
    return this.tokens;
  }

  private emit(kind: TypstTokenKind, end: number) {
    if (end <= this.i) return;
    const text = this.src.slice(this.i, end);
    const last = this.tokens[this.tokens.length - 1];
    if (last && last.kind === kind) last.text += text;
    else this.tokens.push({ kind, text });
    this.i = end;
  }

  /** Emit `re` (sticky) at the current position; false when it does not match. */
  private take(re: RegExp, kind: TypstTokenKind): boolean {
    const m = this.match(re);
    if (m) this.emit(kind, this.i + m.length);
    return m !== null;
  }

  private match(re: RegExp): string | null {
    re.lastIndex = this.i;
    return re.exec(this.src)?.[0] ?? null;
  }

  private comment(): boolean {
    const { src, i } = this;
    if (src.startsWith("//", i)) {
      const nl = src.indexOf("\n", i);
      this.emit("comment", nl < 0 ? src.length : nl);
      return true;
    }
    if (!src.startsWith("/*", i)) return false;
    let depth = 1;
    let j = i + 2;
    while (j < src.length && depth > 0) {
      if (src.startsWith("*/", j)) { depth--; j += 2; }
      else if (src.startsWith("/*", j)) { depth++; j += 2; }
      else j++;
    }
    this.emit("comment", j);
    return true;
  }

  private raw(): boolean {
    const { src, i } = this;
    if (src[i] !== "`") return false;
    let n = 1;
    while (src[i + n] === "`") n++;
    if (n === 2) {
      this.emit("raw", i + 2);
      return true;
    }
    const close = src.indexOf("`".repeat(n), i + n);
    this.emit("raw", close < 0 ? src.length : close + n);
    return true;
  }

  private string(): boolean {
    const { src, i } = this;
    if (src[i] !== '"') return false;
    let j = i + 1;
    while (j < src.length && src[j] !== '"') j += src[j] === "\\" ? 2 : 1;
    this.emit(src[i + 1] === "@" ? "graphRef" : "string", Math.min(j + 1, src.length));
    return true;
  }

  /** Markup until the end, or (inside a content block) past its closing `]`. */
  private markup(inBlock: boolean) {
    const { src } = this;
    let nested = 0;
    let lineStart = true;
    let heading = false;
    let strong = false;
    let emph = false;
    while (this.i < src.length) {
      const c = src[this.i];
      if (c === "\n") {
        heading = false;
        // Unclosed * or _ must not color the rest of the document.
        if (/\n[ \t]*\n/y.test(src.slice(this.i, this.i + 80))) strong = emph = false;
        lineStart = true;
        this.emit("text", this.i + 1);
        continue;
      }
      const style: TypstTokenKind = heading ? "heading" : strong ? "strong" : emph ? "emph" : "text";
      if (c === " " || c === "\t") {
        this.emit(style, this.i + 1);
        continue;
      }
      const atStart = lineStart;
      lineStart = false;
      if (atStart) {
        if (this.take(HEADING, "heading")) { heading = true; continue; }
        if (this.take(LIST_MARKER, "marker")) continue;
      }
      if (this.comment() || this.raw()) continue;
      if (c === "\\" && this.take(ESCAPE, "escape")) continue;
      if (c === "{" && this.take(GRAPH_REF, "graphRef")) continue;
      if (c === "h" && this.take(LINK, "link")) continue;
      if (c === "<" && this.take(LABEL, "label")) continue;
      if (c === "@" && this.take(REF, "label")) continue;
      if (c === "$") { this.math(); continue; }
      if (c === "#") { this.hash(style); continue; }
      if (c === "*" || c === "_") {
        // Inside a word (snake_case) it is plain text.
        const inWord = WORD_CHAR.test(src[this.i - 1] ?? "") && WORD_CHAR.test(src[this.i + 1] ?? "");
        if (!inWord) {
          if (c === "*") strong = !strong;
          else emph = !emph;
          this.emit(c === "*" ? "strong" : "emph", this.i + 1);
          continue;
        }
      }
      if (c === "[") nested++;
      if (c === "]") {
        if (nested > 0) nested--;
        else if (inBlock) { this.emit("punct", this.i + 1); return; }
      }
      this.emit(style, this.i + 1);
    }
  }

  /** `#...` embedded in markup or math. */
  private hash(style: TypstTokenKind) {
    const { src } = this;
    const next = src[this.i + 1] ?? "";
    if (!/[\p{L}_{[("\d$`]/u.test(next)) {
      this.emit(style, this.i + 1);
      return;
    }
    this.i++;
    const word = this.match(IDENT);
    this.i--;
    this.emit(word === null ? "punct" : KEYWORDS.has(word) ? "keyword" : CONSTANTS.has(word) ? "constant" : "func", this.i + 1);
    if (word !== null && LINE_KEYWORDS.has(word)) this.code("line");
    else if (word !== null && BLOCK_KEYWORDS.has(word)) this.conditional();
    else {
      if (word === "context") {
        this.emit("keyword", this.i + word.length);
        this.spaces();
      }
      this.expression();
    }
  }

  private spaces() {
    let j = this.i;
    while (this.src[j] === " " || this.src[j] === "\t") j++;
    this.emit("text", j);
  }

  /** if / for / while: header, block, and any `else` branches. */
  private conditional() {
    for (;;) {
      this.code("block");
      const m = /\s*else(?![\p{L}\p{N}_-])/uy;
      m.lastIndex = this.i;
      const e = m.exec(this.src);
      if (!e) return;
      this.emit("text", this.i + e[0].length - 4);
    }
  }

  /** One value with its directly attached calls, content blocks and fields. */
  private expression() {
    const { src } = this;
    this.codeToken();
    while (this.i < src.length) {
      const c = src[this.i];
      if (c === "(" || c === "[") this.codeToken();
      else if (c === "." && /[\p{L}_]/u.test(src[this.i + 1] ?? "")) {
        this.emit("punct", this.i + 1);
        this.codeToken();
      } else break;
    }
    if (src[this.i] === ";") this.emit("punct", this.i + 1);
  }

  /**
   * Code until `)` / `}` (consumed), the end of the statement ("line"), or
   * past the first block ("block").
   */
  private code(until: ")" | "}" | "line" | "block") {
    const { src } = this;
    while (this.i < src.length) {
      const c = src[this.i];
      if (c === until) { this.emit("punct", this.i + 1); return; }
      if (until === "line" || until === "block") {
        if (c === "\n" || c === "]" || c === ")" || c === "}") return;
        if (c === ";") { this.emit("punct", this.i + 1); return; }
        if (until === "block" && (c === "{" || c === "[")) { this.codeToken(); return; }
      }
      this.codeToken();
    }
  }

  private codeToken() {
    const { src } = this;
    const c = src[this.i];
    if (c === undefined) return;
    if (this.comment() || this.raw() || this.string()) return;
    if (c === "(") { this.emit("punct", this.i + 1); this.code(")"); return; }
    if (c === "{") {
      if (this.take(GRAPH_REF, "graphRef")) return;
      this.emit("punct", this.i + 1);
      this.code("}");
      return;
    }
    if (c === "[") { this.emit("punct", this.i + 1); this.markup(true); return; }
    if (c === "$") { this.math(); return; }
    if (c === "<" && this.take(LABEL, "label")) return;
    if (/\d/.test(c) && this.take(NUMBER, "number")) return;
    const word = this.match(IDENT);
    if (word !== null) {
      const end = this.i + word.length;
      const after = src[end];
      // `name:` is a named argument / dictionary key (but `show heading: ..` reads fine too).
      const kind: TypstTokenKind =
        KEYWORDS.has(word) ? "keyword"
        : CONSTANTS.has(word) ? "constant"
        : after === "(" || after === "[" ? "func"
        : after === ":" ? "param"
        : "text";
      this.emit(kind, end);
      return;
    }
    this.emit(/\s/.test(c) ? "text" : "punct", this.i + 1);
  }

  /** `$ ... $` */
  private math() {
    const { src } = this;
    this.emit("math", this.i + 1);
    while (this.i < src.length) {
      const c = src[this.i];
      if (c === "$") { this.emit("math", this.i + 1); return; }
      if (this.comment() || this.string()) continue;
      if (c === "\\" && this.take(ESCAPE, "escape")) continue;
      if (c === "#") { this.hash("math"); continue; }
      const word = this.match(MATH_WORD);
      this.emit("math", this.i + (word?.length ?? 1));
    }
  }
}

/** Tokens covering `src` exactly (concatenated texts === src). */
export function tokenizeTypst(src: string): TypstToken[] {
  try {
    return new Lexer(src).run();
  } catch {
    // Pathologically deep nesting overflows the stack: show it uncolored.
    return [{ kind: "text", text: src }];
  }
}

/** Colors only: a different weight or slant could change glyph widths and
 *  shift the text away from the textarea's caret. */
export const TYPST_TOKEN_STYLE: Record<TypstTokenKind, { color: string; background?: string }> = {
  text: { color: "#1f2937" },
  comment: { color: "#6b7280" },
  heading: { color: "#c2410c" },
  strong: { color: "#be123c" },
  emph: { color: "#9d174d" },
  marker: { color: "#c2410c" },
  escape: { color: "#b45309" },
  link: { color: "#0369a1" },
  raw: { color: "#334155", background: "#f1f5f9" },
  math: { color: "#0e7490" },
  label: { color: "#a21caf" },
  graphRef: { color: "#6d28d9", background: "#f3e8ff" },
  keyword: { color: "#7c3aed" },
  func: { color: "#1d4ed8" },
  param: { color: "#0f766e" },
  string: { color: "#15803d" },
  number: { color: "#b45309" },
  constant: { color: "#b45309" },
  punct: { color: "#64748b" },
};
