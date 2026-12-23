// Build a self-contained Surco manual from the same Markdown that GitHub renders.
import {
  cpSync,
  existsSync,
  mkdirSync,
  readdirSync,
  readFileSync,
  rmSync,
  statSync,
  writeFileSync,
} from "node:fs";
import { posix as path } from "node:path";
import { fileURLToPath } from "node:url";
import { createHighlighterCore } from "@shikijs/core";
import { createJavaScriptRegexEngine } from "@shikijs/engine-javascript";
import langDiff from "@shikijs/langs/diff";
import langJson from "@shikijs/langs/json";
import langMarkdown from "@shikijs/langs/markdown";
import langRust from "@shikijs/langs/rust";
import langShell from "@shikijs/langs/shellscript";
import langToml from "@shikijs/langs/toml";
import langTypescript from "@shikijs/langs/typescript";
import langYaml from "@shikijs/langs/yaml";
import { JSDOM } from "jsdom";
import { CirclePlay, FileCheck, FileDiff, FolderGit2, Receipt, RotateCcw } from "lucide-react";
import { marked } from "marked";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { parseDocument } from "yaml";

process.chdir(fileURLToPath(new URL("../../", import.meta.url)));

const output = "target/manual";
const examples = "target/manual-examples";
const repository = "https://github.com/eulke/yunta";
const site = "https://eulke.github.io/yunta/";
// Published guides point to the exact commit revision built into the manual.
const revision = process.env.GITHUB_SHA?.match(/^[0-9a-f]{40}$/)?.[0] ?? "main";
const home = "docs/index.md";
const pages = new Map();
const sections = [];

const SURCO_SHIKI_THEME = {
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

const LANG_ALIASES = {
  bash: "shellscript",
  console: "shellscript",
  diff: "diff",
  json: "json",
  jsonc: "json",
  markdown: "markdown",
  md: "markdown",
  rs: "rust",
  rust: "rust",
  sh: "shellscript",
  shell: "shellscript",
  toml: "toml",
  ts: "typescript",
  typescript: "typescript",
  yaml: "yaml",
  yml: "yaml",
  zsh: "shellscript",
};

const CALLOUT_META = {
  CAUTION: {
    cls: "danger",
    icon: '<circle cx="12" cy="12" r="9"/><path d="M12 8v4"/><path d="M12 16h.01"/>',
    label: "Caution",
  },
  IMPORTANT: {
    cls: "accent",
    icon: '<circle cx="12" cy="12" r="9"/><path d="M12 8v5"/><path d="M12 16h.01"/>',
    label: "Important",
  },
  NOTE: {
    cls: "info",
    icon: '<circle cx="12" cy="12" r="9"/><path d="M12 16v-4"/><path d="M12 8h.01"/>',
    label: "Note",
  },
  TIP: {
    cls: "success",
    icon: '<path d="M9 18h6"/><path d="M10 22h4"/><path d="M12 2a7 7 0 0 0-4 12.7V17h8v-2.3A7 7 0 0 0 12 2Z"/>',
    label: "Tip",
  },
  WARNING: {
    cls: "warning",
    icon: '<path d="m21.73 18-8-14a2 2 0 0 0-3.48 0l-8 14A2 2 0 0 0 4 21h16a2 2 0 0 0 1.73-3Z"/><path d="M12 9v4"/><path d="M12 17h.01"/>',
    label: "Warning",
  },
};

const highlighter = await createHighlighterCore({
  themes: [SURCO_SHIKI_THEME],
  langs: [
    langYaml,
    langShell,
    langJson,
    langRust,
    langTypescript,
    langMarkdown,
    langDiff,
    langToml,
  ],
  engine: createJavaScriptRegexEngine(),
});

for (const dir of [output, examples]) {
  rmSync(dir, { force: true, recursive: true });
  mkdirSync(dir, { recursive: true });
}

function save(file, content) {
  mkdirSync(path.dirname(file), { recursive: true });
  writeFileSync(file, content);
}

function escapeHtml(text) {
  return text
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;");
}

function route(file) {
  return path.relative("docs", file).replace(/\.md$/, ".html");
}

function mdRoute(file) {
  return path.relative("docs", file);
}

function slug(text) {
  return text
    .toLowerCase()
    .trim()
    .replace(/[^\p{L}\p{N}\s_-]/gu, "")
    .replace(/\s/g, "-");
}

function stripTailwindTheme(css) {
  const marker = "@theme inline";
  const idx = css.indexOf(marker);
  return idx === -1 ? css : css.slice(0, idx).trimEnd();
}

function findDarkMediaRange(svg) {
  const match = /@media\s*\(\s*prefers-color-scheme:\s*dark\s*\)\s*\{/.exec(svg);
  if (!match) return null;
  const openBrace = match.index + match[0].length - 1;
  let depth = 0;
  for (let i = openBrace; i < svg.length; i += 1) {
    if (svg[i] === "{") depth += 1;
    else if (svg[i] === "}") {
      depth -= 1;
      if (depth === 0) {
        return { start: match.index, innerStart: openBrace + 1, innerEnd: i, end: i + 1 };
      }
    }
  }
  return null;
}

function emitThemedSvgVariants(dir) {
  for (const name of readdirSync(dir)) {
    if (!name.endsWith(".svg") || name.endsWith(".light.svg") || name.endsWith(".dark.svg")) {
      continue;
    }
    const full = path.join(dir, name);
    const raw = readFileSync(full, "utf8");
    const range = findDarkMediaRange(raw);
    if (!range) continue;
    const base = name.slice(0, -4);
    const light = `${raw.slice(0, range.start)}${raw.slice(range.end)}`;
    const dark = `${raw.slice(0, range.start)}${raw.slice(range.innerStart, range.innerEnd)}${raw.slice(range.end)}`;
    writeFileSync(path.join(dir, `${base}.light.svg`), light);
    writeFileSync(path.join(dir, `${base}.dark.svg`), dark);
  }
}

// Fence metadata supplies executable fixtures for scripts/check-manual.sh and file headers.
function parseFenceMeta(langString) {
  const raw = (langString ?? "").trim();
  const [lang = "", meta = ""] = raw.split(/\s+/, 2);
  const match = meta.match(/^(workflow|config|file)=([\w./-]+)$/);
  if (!match) return { lang, kind: null, relative: null };
  const [, kind, name] = match;
  const relative =
    kind === "workflow"
      ? `.yunta/workflows/${name}.yaml`
      : kind === "config"
        ? ".yunta/config.yaml"
        : name;
  return { lang, kind, relative };
}

function example(token, file, fenceFiles) {
  const { kind, relative } = parseFenceMeta(token.lang);
  if (!kind || !relative) return;
  fenceFiles.push(relative);
  const target = path.join(examples, relative);
  if (!target.startsWith(`${examples}/`) || existsSync(target)) {
    throw new Error(`${file}: invalid or duplicate example ${relative}`);
  }
  save(target, `${token.text}\n`);
}

function lineNumberAt(source, offset) {
  let line = 1;
  for (let i = 0; i < offset && i < source.length; i += 1) {
    if (source.charCodeAt(i) === 10) line += 1;
  }
  return line;
}

function extractSteps(source, yaml) {
  const nodes = yaml.get("nodes");
  if (!nodes?.items?.length) return null;
  return nodes.items.map(({ key, value }) => {
    const startOffset = source.lastIndexOf("\n", key.range[0]) + 1;
    const endOffset = value.range[2];
    const startLine = lineNumberAt(source, startOffset);
    const endLine = lineNumberAt(source, Math.max(startOffset, endOffset - 1));
    const afterVal = value.get("after");
    const after = afterVal?.items ? afterVal.items.map((item) => String(item.value)) : [];
    const scopeVal = value.get("scope");
    const scope = scopeVal?.items
      ? scopeVal.items.map((item) => String(item.value))
      : scopeVal
        ? [String(scopeVal)]
        : [];
    const optionsVal = value.get("options");
    const options = optionsVal?.items
      ? optionsVal.items.map((opt) => ({
          id: String(opt.get("id") ?? ""),
          to: opt.get("to") ? String(opt.get("to")) : null,
          max: opt.get("max") ?? null,
        }))
      : [];
    return {
      name: String(key.value),
      kind: String(value.get("kind") ?? "step"),
      invariant: value.get("invariant") === true,
      standby: value.get("standby") === true,
      after,
      scope,
      options,
      startLine,
      endLine,
    };
  });
}

function renderHighlightedLines(source, langKey) {
  const trimmed = source.replace(/\n$/, "");
  const lines = trimmed.split("\n");
  const shikiLang = LANG_ALIASES[langKey.toLowerCase()];
  if (!shikiLang) {
    return lines
      .map(
        (line, i) =>
          `<span class="code-line" data-line="${i + 1}"><span class="ln" aria-hidden="true">${i + 1}</span><span class="lc">${escapeHtml(line) || " "}</span></span>`,
      )
      .join("");
  }
  const { tokens } = highlighter.codeToTokens(trimmed, { lang: shikiLang, theme: "surco" });
  return tokens
    .map((row, i) => {
      const inner = row
        .map((tok) => {
          const text = escapeHtml(tok.content);
          if (!tok.color || tok.color === "var(--s-ink-body)") return text;
          return `<span style="color:${tok.color}">${text}</span>`;
        })
        .join("");
      return `<span class="code-line" data-line="${i + 1}"><span class="ln" aria-hidden="true">${i + 1}</span><span class="lc">${inner || " "}</span></span>`;
    })
    .join("");
}

function upgradeCallouts(main) {
  const doc = main.ownerDocument;
  for (const bq of [...main.querySelectorAll("blockquote")]) {
    const firstP = bq.querySelector(":scope > p:first-child");
    if (!firstP) continue;
    const match = firstP.innerHTML.match(
      /^\s*\[!(NOTE|TIP|IMPORTANT|WARNING|CAUTION)\]\s*(?:<br\s*\/?>|\n)?([\s\S]*)$/,
    );
    if (!match) continue;
    const [, kind, rest] = match;
    const meta = CALLOUT_META[kind];
    const aside = doc.createElement("aside");
    aside.className = `callout callout-${meta.cls}`;
    aside.setAttribute("role", "note");
    const icon = doc.createElement("span");
    icon.className = "callout-icon";
    icon.setAttribute("aria-hidden", "true");
    icon.innerHTML = `<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">${meta.icon}</svg>`;
    const body = doc.createElement("div");
    body.className = "callout-body";
    const title = doc.createElement("p");
    title.className = "callout-title";
    title.textContent = meta.label;
    body.append(title);
    if (rest.trim()) {
      firstP.innerHTML = rest.trim();
      body.append(firstP);
    } else {
      firstP.remove();
    }
    while (bq.firstChild) body.append(bq.firstChild);
    aside.append(icon, body);
    bq.replaceWith(aside);
  }
}

function readPage(file) {
  const markdown = readFileSync(file, "utf8");
  const fenceMeta = [];
  const fenceFiles = [];
  const html = marked.parse(markdown, {
    walkTokens(token) {
      if (token.type === "code") {
        fenceMeta.push(parseFenceMeta(token.lang));
        example(token, file, fenceFiles);
      }
    },
  });
  const { document } = new JSDOM(`<main>${html}</main>`).window;
  const main = document.querySelector("main");
  if (main.querySelectorAll("h1").length !== 1) throw new Error(`${file}: expected one title`);
  const title = main.querySelector("h1").textContent.trim();
  const ids = new Set();
  for (const heading of main.querySelectorAll("h1, h2, h3, h4")) {
    const id = slug(heading.textContent);
    if (!id || ids.has(id)) throw new Error(`${file}: ambiguous heading #${id}`);
    ids.add(id);
    heading.id = id;
    heading.tabIndex = -1;
    if (heading.matches("h2, h3")) {
      const anchor = document.createElement("a");
      anchor.className = "heading-anchor";
      anchor.href = `#${id}`;
      anchor.setAttribute("aria-label", `Link to ${heading.textContent.trim()}`);
      anchor.textContent = "#";
      heading.append(anchor);
    }
  }

  upgradeCallouts(main);

  const codeBlocks = [...main.querySelectorAll("pre > code")];
  for (let i = 0; i < codeBlocks.length; i += 1) {
    const code = codeBlocks[i];
    const meta = fenceMeta[i] ?? { lang: "", relative: null };
    const rawText = code.textContent;
    const langKey =
      meta.lang ||
      [...code.classList].find((c) => c.startsWith("language-"))?.replace("language-", "") ||
      "";
    code.dataset.lang = langKey || "text";
    if (meta.relative) code.dataset.file = meta.relative;
    if (langKey === "yaml" || langKey === "yml") {
      const yaml = parseDocument(rawText);
      if (yaml.errors.length) throw new Error(`${file}: ${yaml.errors[0]}`);
      const steps = extractSteps(rawText, yaml);
      if (steps) code.dataset.steps = JSON.stringify(steps);
    }
    code.innerHTML = renderHighlightedLines(rawText, langKey);
  }

  for (const table of main.querySelectorAll("table")) {
    const first = table.querySelector("th")?.textContent?.trim();
    if (first === "Candidate" || first === "Patch" || first === "Depth") {
      table.dataset.explore = first;
    }
    if (first === "Depth") {
      const routes = [...table.tBodies[0].rows].map((row) => {
        const [depth, steps] = row.cells;
        return [
          depth.textContent.trim().toLowerCase(),
          ...[...steps.querySelectorAll("code")].map((step) => step.textContent.trim()),
        ].join(" ");
      });
      save(`${examples}/routes.txt`, `${routes.join("\n")}\n`);
    }
    const wrap = document.createElement("div");
    wrap.className = "table";
    table.replaceWith(wrap);
    wrap.append(table);
  }

  return { main, ids, title, markdown };
}

const files = readdirSync("docs", { recursive: true })
  .filter((file) => file.endsWith(".md"))
  .map((file) => `docs/${file.replaceAll("\\", "/")}`)
  .sort();
for (const file of [...files, "README.md"]) pages.set(file, readPage(file));

// The home page doubles as the ordered navigation. Every manual page must appear once.
const groups = [];
const index = pages.get(home).main;
const listed = new Set([home]);
for (const list of index.querySelectorAll(":scope > ul")) {
  const items = [...list.querySelectorAll(":scope > li")];
  const docItems = items.map((li) => {
    const a = li.querySelector(
      ":scope > a:first-child, :scope > strong:first-child > a:first-child",
    );
    const href = a?.getAttribute("href") ?? "";
    if (!a || !href.endsWith(".md") || href.startsWith("../") || /^https?:/.test(href)) {
      return null;
    }
    const file = path.join("docs", href);
    const fullText = li.textContent.trim();
    const label = a.textContent.trim();
    const desc = fullText
      .slice(fullText.indexOf(label) + label.length)
      .replace(/^[\s—–-]+/, "")
      .trim();
    return { file, label, desc };
  });
  if (!docItems.length || docItems.some((item) => item === null)) continue;
  list.classList.add("guide-index");
  for (const li of items) {
    const a = li.querySelector(
      ":scope > a:first-child, :scope > strong:first-child > a:first-child",
    );
    if (!a) continue;
    a.classList.add("guide-link");
    const anchorHost = a.parentElement === li ? a : a.parentElement;
    const next = anchorHost.nextSibling;
    if (next && next.nodeType === 3) {
      next.textContent = next.textContent.replace(/^[\s—–-]+/, "");
    }
  }
  const links = docItems.map((entry) => {
    if (!pages.has(entry.file) || listed.has(entry.file)) {
      throw new Error(`Check navigation for ${entry.file}`);
    }
    listed.add(entry.file);
    return entry;
  });
  let heading = list.previousElementSibling;
  while (heading && heading.localName !== "h2") heading = heading.previousElementSibling;
  const headingText = heading
    ? [...heading.childNodes]
        .filter((n) => n.nodeType === 3)
        .map((n) => n.textContent)
        .join("")
        .trim()
    : "Guides";
  groups.push({ heading: headingText, links });
}

for (const [file, { main }] of pages) {
  for (const link of main.querySelectorAll("a, img")) {
    const image = link.localName === "img";
    const attr = image ? "src" : "href";
    const ref = link.getAttribute(attr);
    if (!ref || (image && !link.getAttribute("alt")?.trim())) {
      throw new Error(`${file}: missing link or image description`);
    }
    if (!image && (ref.startsWith("#") || /^(https?:|mailto:)/.test(ref))) continue;
    const [name, hash] = ref.split("#");
    const dest = name ? path.join(path.dirname(file), decodeURIComponent(name)) : file;
    if (
      dest.startsWith("../") ||
      !existsSync(dest) ||
      (hash && pages.has(dest) && !pages.get(dest).ids.has(decodeURIComponent(hash)))
    ) {
      throw new Error(`${file}: broken reference ${ref}`);
    }
    if (image) {
      if (!dest.startsWith("docs/assets/") || !statSync(dest).isFile()) {
        throw new Error(`Invalid image: ${dest}`);
      }
      if (dest.endsWith(".svg")) {
        link.dataset.themedSvg = ref;
      }
      const figure = main.ownerDocument.createElement("figure");
      figure.className = dest.endsWith(".png") ? "shot-figure" : "diagram-figure";
      const preview = main.ownerDocument.createElement("a");
      preview.href = ref;
      preview.className = "media-link";
      if (dest.endsWith(".png")) preview.dataset.lightbox = "true";
      link.replaceWith(figure);
      preview.append(link);
      figure.append(preview);
      continue;
    }
    if (listed.has(dest)) {
      link.setAttribute(attr, ref.replace(/\.md(?=#|$)/, ".html"));
    } else {
      const kind = statSync(dest).isDirectory() ? "tree" : "blob";
      link.href = `${repository}/${kind}/${revision}/${dest}${hash ? `#${hash}` : ""}`;
    }
  }
}

const searchBox = `<div class="search-box" role="search">
      <svg class="search-icon" width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="11" cy="11" r="8"/><path d="m21 21-4.3-4.3"/></svg>
      <input type="search" placeholder="Search manual…" aria-label="Search the manual" aria-controls="results" autocomplete="off">
      <kbd class="search-kbd" aria-hidden="true">/</kbd>
      <div id="results" aria-live="polite" hidden></div>
    </div>`;

// Use the same actions and validated destinations in Markdown and in the offline manual.
const firstSteps = index.querySelector(":scope > h1 + p + ol");
const icons = [CirclePlay, FolderGit2, FileDiff, RotateCcw, FileCheck, Receipt];
if (firstSteps?.children.length !== icons.length) throw new Error("Check the manual task list");
const actions = [...firstSteps.children].map((entry, n) => {
  const link = entry.querySelector("a");
  const detail = entry.textContent.slice(link.textContent.length).replace(/^[ —]+/, "");
  const icon = renderToStaticMarkup(createElement(icons[n], { size: 17, "aria-hidden": true }));
  return `<a href="${escapeHtml(link.getAttribute("href"))}">${icon}<span><strong>${escapeHtml(link.textContent)}</strong>${escapeHtml(detail)}</span></a>`;
});
firstSteps.outerHTML = `${searchBox}<nav class="task-list" aria-label="Start here">${actions.join("")}</nav>
<a class="guide-jump" href="#start-here">All guides ↓</a>`;

const orderedPages = [
  { file: home, label: "Overview", desc: "Start here: mental model, live proof, and navigation." },
  ...groups.flatMap((group) => group.links),
];

const practiceTasks = [
  {
    id: "practice-in-a-new-folder",
    label: "Practice locally",
    aliases: ["practice", "first run", "setup", "getting started"],
  },
  {
    id: "recover-from-a-failed-command",
    label: "Recover a failed check",
    aliases: ["retry", "recovery", "failed run", "exit 7"],
  },
  {
    id: "verify-the-receipt",
    label: "Verify a receipt",
    aliases: ["receipt", "verify receipt", "verification"],
  },
];
const practicePage = files.find((file) =>
  practiceTasks.every(({ id }) => pages.get(file).ids.has(id)),
);
if (!practicePage) throw new Error("Missing practice, recovery or verification heading");

function sidebar(current, prefix) {
  function item({ file, label }) {
    const active = current === file ? ' aria-current="page"' : "";
    return `<a${active} href="${prefix}${route(file)}">${escapeHtml(label)}</a>`;
  }
  return [
    `<p class="nav-group">Start</p>${item({ file: home, label: "Overview" })}`,
    ...practiceTasks.map(
      ({ id, label }) => `<a href="${prefix}${route(practicePage)}#${id}">${escapeHtml(label)}</a>`,
    ),
    ...groups.map(
      (group) =>
        `<p class="nav-group">${escapeHtml(group.heading)}</p>${group.links.map(item).join("")}`,
    ),
  ].join("");
}

function pagerHtml(currentFile, root) {
  const idx = orderedPages.findIndex((p) => p.file === currentFile);
  if (idx === -1) return "";
  const prev = idx > 0 ? orderedPages[idx - 1] : null;
  const next = idx < orderedPages.length - 1 ? orderedPages[idx + 1] : null;
  const prevHtml = prev
    ? `<a class="pager-link prev" href="${root}${route(prev.file)}"><span class="pager-dir">Previous</span><span class="pager-title">${escapeHtml(prev.label)}</span></a>`
    : "<span></span>";
  const nextHtml = next
    ? `<a class="pager-link next" href="${root}${route(next.file)}"><span class="pager-dir">Next</span><span class="pager-title">${escapeHtml(next.label)}</span></a>`
    : "<span></span>";
  return `<nav class="pager" aria-label="Adjacent pages">${prevHtml}${nextHtml}</nav>`;
}

const THEME_INIT_SCRIPT =
  '<script>(function(){try{var t=localStorage.getItem("yunta-manual-theme");if(t==="light"||t==="dark"){document.documentElement.dataset.theme=t;}}catch{}})();</script>';

for (const file of files) {
  if (!listed.has(file)) throw new Error(`Unlisted manual page: ${file}`);
  const { main, title, markdown } = pages.get(file);
  const url = route(file);
  const rawMdUrl = mdRoute(file);
  const prefix = path.relative(path.dirname(url), ".") || ".";
  const root = `${prefix}/`;
  const group =
    groups.find((g) => g.links.some((link) => link.file === file))?.heading ?? "Overview";

  const toc = [];
  let section;
  for (const el of main.children) {
    if (el.matches("h1, h2, h3")) {
      const cleanHeading = [...el.childNodes]
        .filter((n) => n.nodeType === 3 || !n.classList?.contains("heading-anchor"))
        .map((n) => n.textContent)
        .join("")
        .trim();
      section = { title, group, heading: cleanHeading, link: `${url}#${el.id}`, text: "" };
      if (file === practicePage) {
        const task = practiceTasks.find(({ id }) => id === el.id);
        if (task) section.aliases = [task.label.toLowerCase(), ...task.aliases];
      }
      sections.push(section);
      if (el.matches("h2")) {
        toc.push(`<a class="toc-h2" href="#${el.id}">${escapeHtml(cleanHeading)}</a>`);
      } else if (el.matches("h3")) {
        toc.push(`<a class="toc-h3" href="#${el.id}">${escapeHtml(cleanHeading)}</a>`);
      }
    } else if (section && !el.matches('[role="search"]')) {
      section.text += ` ${el.textContent.replace(/\s+/g, " ")}`;
    }
  }

  const crumbHtml =
    file === home
      ? '<nav class="breadcrumb" aria-label="Breadcrumb"><span>Manual</span><span aria-hidden="true">/</span><strong>Overview</strong></nav>'
      : `<nav class="breadcrumb" aria-label="Breadcrumb"><a href="${root}index.html">Manual</a><span aria-hidden="true">/</span><span>${escapeHtml(group)}</span></nav>`;

  const mobileToc = toc.length
    ? `<details class="mobile-toc"><summary>On this page</summary><div class="mobile-toc-links">${toc.join("")}</div></details>`
    : "";

  // Mirror raw Markdown next to HTML for agents and one-click Copy Markdown.
  save(path.join(output, rawMdUrl), markdown);

  save(
    path.join(output, url),
    `<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>${escapeHtml(title)} · Yunta</title>
  <meta property="og:title" content="${escapeHtml(title)} · Yunta">
  <meta property="og:type" content="website">
  <meta property="og:url" content="${site}${url}">
  <meta property="og:image" content="${site}assets/yunta-light.png">
  <meta property="og:image:alt" content="Yunta. Agents write code. Yunta runs the workflow.">
  <meta name="twitter:card" content="summary_large_image">
  <link rel="icon" type="image/svg+xml" href="${root}assets/buey.svg">
  <link rel="apple-touch-icon" href="${root}assets/apple-touch-icon.png">
  ${THEME_INIT_SCRIPT}
  <link rel="stylesheet" href="${root}manual.css">
  <script defer src="${root}search.js"></script>
  <script defer src="${root}manual.js"></script>
</head>
<body data-root="${root}" data-md="${escapeHtml(rawMdUrl)}" class="${file === home ? "home" : "guide"}">
  <a class="skip" href="#content">Skip to content</a>
  <header class="site-header"><div class="bar">
    <button id="menu" type="button" aria-expanded="false" aria-controls="topics" aria-label="Toggle navigation">
      <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" aria-hidden="true"><path d="M4 7h16M4 12h16M4 17h16"/></svg>
      <span>Menu</span>
    </button>
    <a class="brand" href="${root}index.html">
      <img src="${root}assets/yunta.svg" data-themed-svg="${root}assets/yunta.svg" alt="Yunta" width="98" height="26">
      <span>Manual</span>
    </a>
    ${file === home ? `<a class="practice" href="${root}${route(practicePage)}#${practiceTasks[0].id}">Try an example</a>` : searchBox}
    <div class="header-actions">
      <button id="theme-toggle" type="button" aria-label="Switch color theme" title="Theme: auto">
        <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="12" cy="12" r="4"/><path d="M12 2v2M12 20v2M4.93 4.93l1.41 1.41M17.66 17.66l1.41 1.41M2 12h2M20 12h2M4.93 19.07l1.41-1.41M17.66 6.34l1.41-1.41"/></svg>
        <span class="theme-label">Auto</span>
      </button>
      <a class="repo" href="${repository}">GitHub<svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M7 17 17 7"/><path d="M7 7h10v10"/></svg></a>
    </div>
  </div></header>
  <div class="layout">
    <nav id="topics" aria-label="Manual">${sidebar(file, root)}</nav>
    <main id="content" tabindex="-1">
      ${file === home ? main.innerHTML : ""}
      <div class="article-meta">
        ${crumbHtml}
        <div class="article-tools">
          <button type="button" class="copy-md" data-md-source="${escapeHtml(root + rawMdUrl)}" aria-label="Copy page as Markdown">
            <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect x="9" y="9" width="13" height="13" rx="2"/><path d="M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1"/></svg>
            <span>Copy Markdown</span>
          </button>
          <a class="raw-md" href="${root}${rawMdUrl}" title="Open raw Markdown">.md</a>
        </div>
      </div>
      ${file === home ? "" : mobileToc + main.innerHTML}
      ${pagerHtml(file, root)}
      <footer class="page-footer">
        <div class="footer-left">
          <a href="${root}index.html">Manual home</a>
          <a href="${root}llms.txt">llms.txt</a>
        </div>
        <a href="${repository}/blob/${revision}/${file}">View source ↗</a>
      </footer>
    </main>
    <aside class="toc" aria-label="On this page"><p>On this page</p>${toc.join("")}</aside>
  </div>
  <script type="text/plain" id="page-markdown">${markdown.replaceAll("</script>", "<\\/script>")}</script>
</body>
</html>`,
  );
}

// Concatenate Surco design tokens directly into manual.css so every surface shares one palette.
const surcoCss = stripTailwindTheme(readFileSync("web/src/tokens/surco.css", "utf8"));
const manualCss = readFileSync("web/manual/manual.css", "utf8");
save(`${output}/manual.css`, `${surcoCss}\n\n${manualCss}`);
cpSync("web/manual/manual.js", `${output}/manual.js`);
cpSync("docs/assets", `${output}/assets`, { recursive: true });
cpSync("web/src/brand", `${output}/assets`, { recursive: true });
emitThemedSvgVariants(`${output}/assets`);
save(`${output}/search.js`, `window.manualSections = ${JSON.stringify(sections)};\n`);

// Emit llms.txt and llms-full.txt for coding agents and LLM workflows.
const llmsLines = [
  "# Yunta Manual",
  "",
  "> Yunta is a workflow engine for software teams working with coding agents. Workflows live in Git, runs execute inside OS confinement, invariants verify candidate diffs outside the editing agent, and replay derives state from an append-only event log.",
  "",
  `- Full manual (single file): ${site}llms-full.txt`,
  `- Repository: ${repository}`,
  "",
  "## Overview",
  `- [Overview](${site}index.md): Mental model, live proof explorer, and manual entry points.`,
  "",
];
for (const group of groups) {
  llmsLines.push(`## ${group.heading}`);
  for (const link of group.links) {
    const suffix = link.desc ? `: ${link.desc}` : "";
    llmsLines.push(`- [${link.label}](${site}${mdRoute(link.file)})${suffix}`);
  }
  llmsLines.push("");
}
save(`${output}/llms.txt`, llmsLines.join("\n"));

const fullManual = orderedPages
  .map((entry) => {
    const { markdown } = pages.get(entry.file);
    return `<!-- Source: ${entry.file} (${site}${mdRoute(entry.file)}) -->\n\n${markdown.trim()}`;
  })
  .join("\n\n---\n\n");
save(`${output}/llms-full.txt`, `${fullManual}\n`);

console.log(
  `Checked ${files.length} pages, README links, and emitted llms.txt. Open ${output}/index.html`,
);
