// Build a portable manual from the same Markdown that GitHub displays.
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
import { JSDOM } from "jsdom";
import { marked } from "marked";
import { parseDocument } from "yaml";

process.chdir(fileURLToPath(new URL("../../", import.meta.url)));
const output = "target/manual";
const examples = "target/manual-examples";
const repository = "https://github.com/eulke/yunta";
const site = "https://eulke.github.io/yunta/";
// A published guide points to the exact source and examples used for its build.
const revision = process.env.GITHUB_SHA?.match(/^[0-9a-f]{40}$/)?.[0] ?? "main";
const home = "docs/index.md";
const pages = new Map();
const sections = [];

for (const dir of [output, examples]) {
  rmSync(dir, { force: true, recursive: true });
  mkdirSync(dir, { recursive: true });
}
function save(file, content) {
  mkdirSync(path.dirname(file), { recursive: true });
  writeFileSync(file, content);
}

function escapeHtml(text) {
  return text.replaceAll("&", "&amp;").replaceAll("<", "&lt;").replaceAll('"', "&quot;");
}

function route(file) {
  return path.relative("docs", file).replace(/\.md$/, ".html");
}

function slug(text) {
  return text
    .toLowerCase()
    .trim()
    .replace(/[^\p{L}\p{N}\s_-]/gu, "")
    .replace(/\s/g, "-");
}

// Fence metadata gives the CLI smoke test the exact files a reader copies.
function example(token, file) {
  const [, kind, name] = token.lang?.match(/^\w+ (workflow|config|file)=([\w./-]+)$/) ?? [];
  if (!kind) return;
  const relative =
    kind === "workflow"
      ? `.yunta/workflows/${name}.yaml`
      : kind === "config"
        ? ".yunta/config.yaml"
        : name;
  const target = path.join(examples, relative);
  if (!target.startsWith(`${examples}/`) || existsSync(target)) {
    throw new Error(`${file}: invalid or duplicate example ${relative}`);
  }
  save(target, `${token.text}\n`);
}

function traceNodes(code, yaml) {
  const nodes = yaml.get("nodes");
  if (!nodes) return;
  const steps = nodes.items.map(({ key, value }) => {
    const start = key.range[0];
    const end = value.range[2];
    return {
      name: key.value,
      kind: value.get("kind"),
      start: code.textContent.lastIndexOf("\n", start) + 1,
      end,
    };
  });
  code.dataset.steps = JSON.stringify(steps);
}

function readPage(file) {
  const markdown = readFileSync(file, "utf8");
  const html = marked.parse(markdown, {
    walkTokens(token) {
      if (token.type === "code") example(token, file);
    },
  });
  const { document } = new JSDOM(`<main>${html}</main>`).window;
  const main = document.querySelector("main");
  if (main.querySelectorAll("h1").length !== 1) throw new Error(`${file}: expected one title`);
  const title = main.querySelector("h1").textContent;
  const ids = new Set();
  for (const heading of main.querySelectorAll("h1, h2, h3, h4")) {
    const id = slug(heading.textContent);
    if (!id || ids.has(id)) throw new Error(`${file}: ambiguous heading #${id}`);
    ids.add(id);
    heading.id = id;
  }

  for (const block of main.querySelectorAll("pre code.language-yaml")) {
    const yaml = parseDocument(block.textContent);
    if (yaml.errors.length) throw new Error(`${file}: ${yaml.errors[0]}`);
    traceNodes(block, yaml);
  }
  for (const table of main.querySelectorAll("table")) {
    const first = table.querySelector("th")?.textContent;
    if (first === "Patch" || first === "Depth") table.dataset.explore = first;
    if (first === "Depth") {
      const routes = [...table.tBodies[0].rows].map((row) => {
        const [depth, steps] = row.cells;
        return [
          depth.textContent.toLowerCase(),
          ...[...steps.querySelectorAll("code")].map((step) => step.textContent),
        ].join(" ");
      });
      save(`${examples}/routes.txt`, `${routes.join("\n")}\n`);
    }
    const wrap = document.createElement("div");
    wrap.className = "table";
    table.replaceWith(wrap);
    wrap.append(table);
  }
  return { main, ids, title };
}

const files = readdirSync("docs", { recursive: true })
  .filter((file) => file.endsWith(".md"))
  .map((file) => `docs/${file.replaceAll("\\", "/")}`)
  .sort();
for (const file of [...files, "README.md"]) pages.set(file, readPage(file));

// The home page doubles as the ordered navigation. A missing guide is a build error.
const groups = [];
const index = pages.get(home).main;
const listed = new Set([home]);
for (const list of index.querySelectorAll(":scope > ul")) {
  const links = [...list.querySelectorAll("li > a:first-child")].map((a) => {
    const file = path.join("docs", a.getAttribute("href"));
    if (!pages.has(file) || listed.has(file)) throw new Error(`Check navigation for ${file}`);
    listed.add(file);
    return { file, label: a.textContent };
  });
  let heading = list.previousElementSibling;
  while (heading && heading.localName !== "h2") heading = heading.previousElementSibling;
  groups.push({ heading: heading.textContent, links });
}

for (const [file, { main }] of pages) {
  for (const link of main.querySelectorAll("a, img")) {
    const image = link.localName === "img";
    const attr = image ? "src" : "href";
    const ref = link.getAttribute(attr);
    if (!ref || (image && !link.getAttribute("alt")?.trim())) {
      throw new Error(`${file}: missing link or image description`);
    }
    if (!image && /^(https?:|mailto:)/.test(ref)) continue;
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
      if (!dest.startsWith("docs/assets/") || !statSync(dest).isFile())
        throw new Error(`Invalid image: ${dest}`);
      const preview = main.ownerDocument.createElement("a");
      preview.href = ref;
      link.replaceWith(preview);
      preview.append(link);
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

function sidebar(current, prefix) {
  function item({ file, label }) {
    const active = current === file ? ' aria-current="page"' : "";
    return `<a${active} href="${prefix}${route(file)}">${escapeHtml(label)}</a>`;
  }
  return [
    item({ file: home, label: "Overview" }),
    ...groups.map(
      (group) => `<p>${escapeHtml(group.heading)}</p>${group.links.map(item).join("")}`,
    ),
  ].join("");
}

for (const file of files) {
  if (!listed.has(file)) throw new Error(`Unlisted manual page: ${file}`);
  const { main, title } = pages.get(file);
  const url = route(file);
  const prefix = path.relative(path.dirname(url), ".") || ".";
  const root = `${prefix}/`;
  const group =
    groups.find((g) => g.links.some((link) => link.file === file))?.heading ?? "Overview";
  const toc = [];
  let section;
  for (const el of main.children) {
    if (el.matches("h1, h2, h3")) {
      section = { title, heading: el.textContent, link: `${url}#${el.id}`, text: "" };
      sections.push(section);
      if (el.matches("h2")) toc.push(`<a href="#${el.id}">${escapeHtml(el.textContent)}</a>`);
    } else if (section) section.text += ` ${el.textContent.replace(/\s+/g, " ")}`;
  }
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
  <link rel="stylesheet" href="${root}manual.css">
  <script defer src="${root}search.js"></script>
  <script defer src="${root}manual.js"></script>
</head>
<body data-root="${root}" class="${file === home ? "home" : "guide"}">
  <a class="skip" href="#content">Skip to content</a>
  <header><div class="bar">
    <button id="menu" aria-expanded="false" aria-controls="topics">Menu</button>
    <a class="brand" href="${root}index.html">
      <img src="${root}assets/yunta.svg" alt="Yunta" width="107" height="28">
      <span>Manual</span>
    </a>
    <div role="search">
      <input type="search" placeholder="Search" aria-label="Search the manual" aria-controls="results" autocomplete="off">
      <div id="results" hidden></div>
    </div>
    <a class="repo" href="${repository}">GitHub ↗</a>
  </div></header>
  <div class="layout">
    <nav id="topics" aria-label="Manual">${sidebar(file, root)}</nav>
    <main id="content" tabindex="-1">
      <div class="eyebrow">${escapeHtml(group)}</div>
      ${main.innerHTML}
      <footer><a href="${root}index.html">Manual home</a><a href="${repository}/blob/${revision}/${file}">View source ↗</a></footer>
    </main>
    <aside aria-label="On this page"><p>On this page</p>${toc.join("")}</aside>
  </div>
</body>
</html>`,
  );
}
for (const name of ["manual.css", "manual.js"]) cpSync(`web/manual/${name}`, `${output}/${name}`);
cpSync("docs/assets", `${output}/assets`, { recursive: true });
cpSync("web/src/brand", `${output}/assets`, { recursive: true });
save(`${output}/search.js`, `window.manualSections = ${JSON.stringify(sections)};\n`);
console.log(`Checked ${files.length} pages and README links. Open ${output}/index.html`);
