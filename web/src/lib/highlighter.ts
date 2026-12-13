import {
  createHighlighterCore,
  type HighlighterCore,
  type LanguageRegistration,
  type ThemeRegistrationRaw,
} from "@shikijs/core";
import { createJavaScriptRegexEngine } from "@shikijs/engine-javascript";

export interface HighlightedToken {
  content: string;
  color: string | undefined;
}

const SURCO_SHIKI_THEME: ThemeRegistrationRaw = {
  name: "surco",
  type: "light",
  settings: [
    { settings: { foreground: "var(--s-ink-body)", background: "transparent" } },
    {
      scope: ["comment", "punctuation.definition.comment"],
      settings: { foreground: "var(--s-syntax-comment)" },
    },
    {
      scope: [
        "keyword",
        "storage.type",
        "storage.modifier",
        "keyword.control",
        "keyword.operator.logical",
      ],
      settings: { foreground: "var(--s-syntax-keyword)" },
    },
    {
      scope: [
        "entity.name.type",
        "support.type",
        "entity.other.inherited-class",
        "entity.name.namespace",
      ],
      settings: { foreground: "var(--s-syntax-type)" },
    },
    {
      scope: ["entity.name.function", "support.function", "meta.function-call"],
      settings: { foreground: "var(--s-syntax-function)" },
    },
    {
      scope: ["string", "punctuation.definition.string", "constant.other.symbol"],
      settings: { foreground: "var(--s-syntax-string)" },
    },
    {
      scope: ["constant.numeric", "constant.language", "constant.character"],
      settings: { foreground: "var(--s-syntax-number)" },
    },
    {
      scope: [
        "entity.other.attribute-name",
        "meta.attribute",
        "entity.name.tag",
        "support.type.property-name",
      ],
      settings: { foreground: "var(--s-syntax-attribute)" },
    },
    {
      scope: ["entity.name.function.macro", "support.macro", "meta.preprocessor"],
      settings: { foreground: "var(--s-syntax-macro)" },
    },
  ],
};

type LangLoader = () => Promise<{ default: LanguageRegistration[] | LanguageRegistration }>;

const LANG_LOADERS: Record<string, LangLoader> = {
  rust: () => import("@shikijs/langs/rust"),
  typescript: () => import("@shikijs/langs/typescript"),
  tsx: () => import("@shikijs/langs/tsx"),
  javascript: () => import("@shikijs/langs/javascript"),
  yaml: () => import("@shikijs/langs/yaml"),
  json: () => import("@shikijs/langs/json"),
  markdown: () => import("@shikijs/langs/markdown"),
  shellscript: () => import("@shikijs/langs/shellscript"),
  python: () => import("@shikijs/langs/python"),
  go: () => import("@shikijs/langs/go"),
  sql: () => import("@shikijs/langs/sql"),
  toml: () => import("@shikijs/langs/toml"),
  diff: () => import("@shikijs/langs/diff"),
};

let highlighterPromise: Promise<HighlighterCore> | null = null;
const loadedLangs = new Set<string>();

async function getHighlighter(): Promise<HighlighterCore> {
  if (!highlighterPromise) {
    highlighterPromise = createHighlighterCore({
      themes: [SURCO_SHIKI_THEME],
      langs: [],
      engine: createJavaScriptRegexEngine(),
    });
  }
  return highlighterPromise;
}

export async function highlightCodeLines(
  lines: readonly string[],
  lang: string,
): Promise<HighlightedToken[][]> {
  const loader = LANG_LOADERS[lang];
  if (!loader) {
    return lines.map((line) => [{ content: line, color: undefined }]);
  }
  try {
    const hl = await getHighlighter();
    if (!loadedLangs.has(lang)) {
      const mod = await loader();
      await hl.loadLanguage(mod.default);
      loadedLangs.add(lang);
    }
    const result = hl.codeToTokens(lines.join("\n"), {
      lang,
      theme: "surco",
    });
    return result.tokens.map((row) =>
      row.map((token) => ({
        content: token.content,
        color: token.color,
      })),
    );
  } catch {
    return lines.map((line) => [{ content: line, color: undefined }]);
  }
}
