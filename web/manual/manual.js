// Progressive enhancements for the offline Yunta manual. All content stays readable without JS.
const menu = document.querySelector("#menu");
const search = document.querySelector('input[type="search"]');
const results = document.querySelector("#results");
const themeBtn = document.querySelector("#theme-toggle");

function element(tag, text, className) {
  const node = document.createElement(tag);
  if (text) node.textContent = text;
  if (className) node.className = className;
  return node;
}

function toggleMenu(open) {
  if (!menu) return;
  menu.setAttribute("aria-expanded", String(open));
  document.body.classList.toggle("open", open);
}
menu?.addEventListener("click", () => toggleMenu(menu.getAttribute("aria-expanded") !== "true"));

function focusSection() {
  const target = document.getElementById(location.hash.slice(1));
  if (!target?.matches("main :is(h1,h2,h3,h4)")) return;
  const header = document.querySelector(".site-header");
  target.style.scrollMarginTop = `${(header?.offsetHeight ?? 0) + 12}px`;
  target.focus({ preventScroll: true });
  target.scrollIntoView({ block: "start" });
}
window.addEventListener("hashchange", focusSection);
window.addEventListener("load", focusSection);
document.addEventListener("click", (event) => {
  const link = event.target.closest("#topics a, #results a");
  if (!link) return;
  toggleMenu(false);
  if (link.href === location.href && link.hash) focusSection();
});

// Theme switcher (auto -> dark -> light) + themed SVG asset sync.
const THEME_ORDER = ["auto", "dark", "light"];
function readTheme() {
  const current = document.documentElement.dataset.theme;
  return current === "light" || current === "dark" ? current : "auto";
}

function syncThemedSvgs(mode) {
  for (const img of document.querySelectorAll("img[data-themed-svg]")) {
    const base = img.dataset.themedSvg;
    if (!base?.endsWith(".svg")) continue;
    const stem = base.slice(0, -4);
    img.src = mode === "auto" ? base : `${stem}.${mode}.svg`;
  }
}

function applyTheme(mode, persist) {
  if (mode === "auto") {
    delete document.documentElement.dataset.theme;
  } else {
    document.documentElement.dataset.theme = mode;
  }
  if (persist) {
    try {
      if (mode === "auto") localStorage.removeItem("yunta-manual-theme");
      else localStorage.setItem("yunta-manual-theme", mode);
    } catch {
      // Ignore restricted storage on file:// origins.
    }
  }
  if (themeBtn) {
    const label = mode[0].toUpperCase() + mode.slice(1);
    themeBtn.title = `Theme: ${label}`;
    themeBtn.setAttribute("aria-label", `Switch color theme (current: ${label})`);
    const span = themeBtn.querySelector(".theme-label");
    if (span) span.textContent = label;
  }
  syncThemedSvgs(mode);
}

applyTheme(readTheme(), false);
themeBtn?.addEventListener("click", () => {
  const current = readTheme();
  const next = THEME_ORDER[(THEME_ORDER.indexOf(current) + 1) % THEME_ORDER.length];
  applyTheme(next, true);
});

// Copy Markdown button using embedded raw Markdown (works offline on file:// without fetch).
for (const btn of document.querySelectorAll(".copy-md")) {
  btn.addEventListener("click", async () => {
    const raw = document.querySelector("#page-markdown")?.textContent ?? "";
    const label = btn.querySelector("span");
    try {
      await navigator.clipboard.writeText(raw);
      if (label) label.textContent = "Copied";
    } catch {
      const area = document.createElement("textarea");
      area.value = raw;
      area.style.position = "fixed";
      area.style.opacity = "0";
      document.body.append(area);
      area.select();
      document.execCommand("copy");
      area.remove();
      if (label) label.textContent = "Copied";
    }
    setTimeout(() => {
      if (label) label.textContent = "Copy Markdown";
    }, 1800);
  });
}

// Snippet search with section group badges and highlighted query terms.
function buildSnippet(text, terms) {
  const clean = text.replace(/\s+/g, " ").trim();
  if (!clean) return null;
  const lower = clean.toLowerCase();
  let hit = -1;
  for (const term of terms) {
    const idx = lower.indexOf(term);
    if (idx !== -1 && (hit === -1 || idx < hit)) hit = idx;
  }
  const start = hit === -1 ? 0 : Math.max(0, hit - 38);
  const end = Math.min(clean.length, start + 118);
  const slice = `${start > 0 ? "…" : ""}${clean.slice(start, end)}${end < clean.length ? "…" : ""}`;
  const container = element("span", null, "result-snippet");
  const escaped = terms.map((t) => t.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")).join("|");
  const regex = new RegExp(`(${escaped})`, "gi");
  const parts = slice.split(regex);
  for (let i = 0; i < parts.length; i += 1) {
    if (!parts[i]) continue;
    if (i % 2 === 1) container.append(element("mark", parts[i]));
    else container.append(document.createTextNode(parts[i]));
  }
  return container;
}

function findSections() {
  if (!search || !results || !window.manualSections) return;
  const query = search.value.trim().toLowerCase();
  results.replaceChildren();
  results.hidden = !query;
  if (!query) return;
  const terms = query.split(/\s+/).filter(Boolean);
  const matches = [];
  for (const entry of window.manualSections) {
    const heading = entry.heading.toLowerCase();
    const title = entry.title.toLowerCase();
    const aliases = entry.aliases ?? [];
    const text = `${heading} ${title} ${entry.text.toLowerCase()} ${aliases.join(" ")}`;
    if (terms.every((term) => text.includes(term))) {
      const score = aliases.includes(query)
        ? 5
        : heading.includes(query)
          ? 4
          : title.includes(query)
            ? 3
            : entry.text.toLowerCase().includes(query)
              ? 2
              : 1;
      matches.push({ entry, score });
    }
  }
  matches.sort((a, b) => b.score - a.score);
  for (const { entry } of matches.slice(0, 10)) {
    const link = element("a");
    link.href = document.body.dataset.root + entry.link;
    const head = element("span", null, "result-head");
    head.append(element("span", entry.heading));
    if (entry.group) head.append(element("span", entry.group, "result-group"));
    link.append(head);
    if (entry.title !== entry.heading) link.append(element("small", entry.title, "result-meta"));
    const snippet = buildSnippet(entry.text, terms);
    if (snippet) link.append(snippet);
    link.addEventListener("click", () => {
      results.hidden = true;
      search.value = "";
      toggleMenu(false);
    });
    results.append(link);
  }
  if (!matches.length) results.append(element("p", "No matches. Try a shorter phrase."));
  fitResults();
}

function fitResults() {
  if (!results || results.hidden) return;
  results.style.right = "";
  const left = results.getBoundingClientRect().left;
  if (left < 8) results.style.right = `${left - 8}px`;
}

window.addEventListener("resize", fitResults);
search?.addEventListener("input", findSections);
search?.addEventListener("focus", findSections);

document.addEventListener("click", (event) => {
  if (results && !event.target.closest('[role="search"]')) results.hidden = true;
  if (!event.target.closest("#topics, #menu")) toggleMenu(false);
});

document.addEventListener("keydown", (event) => {
  if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === "k") {
    event.preventDefault();
    search?.focus();
    search?.select();
    return;
  }
  if (event.key === "Escape") {
    if (results && !results.hidden) {
      search?.focus();
      results.hidden = true;
    } else if (document.body.classList.contains("open")) {
      toggleMenu(false);
      menu?.focus();
    }
  }
  const tag = event.target?.tagName;
  const typing = tag === "INPUT" || tag === "TEXTAREA" || event.target?.isContentEditable;
  if (event.key === "/" && !event.metaKey && !event.ctrlKey && !typing) {
    event.preventDefault();
    search?.focus();
  }
  if (!results || results.hidden || !event.target.closest('[role="search"]')) return;
  if (event.key === "Enter" && event.target === search && !event.isComposing)
    results.querySelector("a")?.click();
  if (event.key === "ArrowDown" || event.key === "ArrowUp") {
    event.preventDefault();
    const next =
      event.target === search
        ? results.querySelector("a")
        : event.key === "ArrowDown"
          ? event.target.nextElementSibling
          : event.target.previousElementSibling;
    (next ?? search).focus();
  }
});

// Interactive Studio explorers built directly from the Markdown tables (GitHub + offline parity).
function explorer(table) {
  const kind = table.dataset.explore;
  const isCandidate = kind === "Candidate" || kind === "Patch";
  const rows = [...table.tBodies[0].rows].map((row) =>
    [...row.cells].map((cell) => cell.textContent.trim()),
  );
  const panel = element("section", null, "explorer");
  const head = element("div", null, "explorer-head");
  const choices = element("div", null, "choices");
  choices.setAttribute("role", "group");
  choices.setAttribute("aria-label", isCandidate ? "Compare candidates" : "Choose a depth");
  const badge = isCandidate ? element("span", null, "explorer-badge") : null;
  head.append(choices);
  if (badge) head.append(badge);

  const stage = element("div", null, "explorer-stage");
  const output = element("div");
  output.id = isCandidate ? "outcome" : "route";
  output.setAttribute("aria-live", "polite");
  stage.append(output);

  const foot = isCandidate ? element("div", null, "explorer-foot") : null;
  panel.append(head, stage);
  if (foot) panel.append(foot);

  function choose(index) {
    for (const [n, button] of [...choices.children].entries()) {
      button.setAttribute("aria-pressed", String(n === index));
    }
    const [, col2, col3, col4, col5] = rows[index];
    const track = element("ol", null, "track");
    output.replaceChildren(track);
    if (isCandidate) {
      const blocked = /fail|block|denied/i.test(col4);
      panel.dataset.result = blocked ? "blocked" : "review";
      if (badge) {
        badge.textContent = blocked ? "Blocked · Review locked" : "Pass · Review gate open";
      }
      for (const [label, value] of [
        ["Agent change", col2],
        ["Engine check", col3],
        [`Invariant ${col4.toLowerCase()}`, col5],
      ]) {
        const node = element("li");
        node.append(element("small", label), element("strong", value));
        track.append(node);
      }
      if (foot) {
        foot.replaceChildren();
        const trail = element("span");
        trail.append(
          document.createTextNode("Event log: "),
          element("code", blocked ? "delivery_judged (fail)" : "delivery_judged (pass)"),
          document.createTextNode(" -> "),
          element("code", blocked ? "decision_opened (recovery)" : "node_started (review)"),
        );
        foot.append(trail, element("span", "Deterministic replay"));
      }
    } else {
      for (const name of col2.split("→")) track.append(element("li", name.trim()));
      output.append(element("p", col3));
    }
  }

  for (const [index, [label]] of rows.entries()) {
    const button = element("button", label);
    button.type = "button";
    button.setAttribute("aria-controls", output.id);
    button.addEventListener("click", () => choose(index));
    choices.append(button);
  }
  choose(0);
  table.parentElement.replaceWith(panel);
}
for (const table of document.querySelectorAll("table[data-explore]")) explorer(table);

// Code shells with copy action and synchronized Workflow Graph <-> YAML line tracer.
function extractCodeText(code) {
  const lines = [...code.querySelectorAll(".lc")];
  if (lines.length) {
    return lines
      .map((line) => {
        const t = line.textContent;
        return t === " " ? "" : t;
      })
      .join("\n");
  }
  return code.textContent;
}

function clearStepHighlight(code) {
  for (const mark of [...code.querySelectorAll("mark.step-highlight")]) {
    while (mark.firstChild) mark.before(mark.firstChild);
    mark.remove();
  }
}

function applyStepHighlight(code, startLine, endLine) {
  clearStepHighlight(code);
  const matching = [...code.querySelectorAll(".code-line")].filter((el) => {
    const n = Number(el.dataset.line);
    return n >= startLine && n <= endLine;
  });
  if (!matching.length) return;
  const mark = element("mark", null, "step-highlight");
  matching[0].before(mark);
  for (const line of matching) mark.append(line);
  mark.scrollIntoView({ block: "nearest" });
}

for (const pre of document.querySelectorAll("pre")) {
  const code = pre.querySelector("code");
  if (!code) continue;
  const source = extractCodeText(code);
  const shell = element("div", null, "code-shell");
  const bar = element("div", null, "codebar");
  const meta = element("div", null, "code-meta");
  if (code.dataset.file) {
    meta.append(element("span", code.dataset.file, "code-file"));
  } else {
    meta.append(element("span", code.dataset.lang || "text", "code-lang"));
  }

  const copy = element("button", "Copy");
  copy.type = "button";
  copy.setAttribute("aria-label", "Copy code");
  copy.addEventListener("click", async () => {
    try {
      await navigator.clipboard.writeText(source);
      copy.textContent = "Copied";
    } catch {
      window.getSelection()?.selectAllChildren(code);
      copy.textContent = "Selected";
    }
    setTimeout(() => {
      copy.textContent = "Copy";
    }, 1800);
  });

  const stepsWrap = element("div", null, "steps");
  let graphSection = null;
  if (code.dataset.steps) {
    const parsedSteps = JSON.parse(code.dataset.steps);
    const pillButtons = new Map();
    const graphButtons = new Map();
    let activeName = null;

    function selectStep(name) {
      activeName = activeName === name ? null : name;
      for (const [key, btn] of pillButtons) {
        btn.setAttribute("aria-pressed", String(activeName === key));
      }
      for (const [key, btn] of graphButtons) {
        btn.setAttribute("aria-pressed", String(activeName === key));
      }
      if (!activeName) {
        clearStepHighlight(code);
        return;
      }
      const found = parsedSteps.find((s) => s.name === activeName);
      if (found) applyStepHighlight(code, found.startLine, found.endLine);
    }

    if (parsedSteps.length >= 2) {
      graphSection = element("div", null, "yaml-graph");
      const track = element("div", null, "yaml-graph-track");
      for (const step of parsedSteps) {
        const nodeBtn = element("button", null, "yaml-graph-node");
        nodeBtn.type = "button";
        nodeBtn.setAttribute("aria-pressed", "false");
        const top = element("span", null, "yg-top");
        top.append(element("span", step.name, "yg-name"));
        const role = step.invariant ? "invariant" : step.kind;
        const badgeCls =
          role === "invariant"
            ? "yg-kind yg-kind-invariant"
            : role === "gate"
              ? "yg-kind yg-kind-gate"
              : role === "agent" || role === "tasks"
                ? "yg-kind yg-kind-agent"
                : "yg-kind";
        top.append(element("span", role, badgeCls));
        const subText = step.invariant
          ? "delivery check"
          : step.scope.length
            ? `scope: ${step.scope.join(", ")}`
            : step.options.length
              ? step.options.map((o) => o.id).join(" | ")
              : step.after.length
                ? `after: ${step.after.join(", ")}`
                : step.kind;
        nodeBtn.append(top, element("span", subText, "yg-sub"));
        nodeBtn.addEventListener("click", () => selectStep(step.name));
        graphButtons.set(step.name, nodeBtn);
        track.append(nodeBtn);
      }
      graphSection.append(track);
      stepsWrap.append(element("span", "Click a step to trace", "code-hint"));
    } else {
      for (const step of parsedSteps) {
        const btn = element("button", `${step.name} · ${step.kind}`);
        btn.type = "button";
        btn.setAttribute("aria-pressed", "false");
        btn.addEventListener("click", () => selectStep(step.name));
        pillButtons.set(step.name, btn);
        stepsWrap.append(btn);
      }
    }
  }

  bar.append(meta, stepsWrap, copy);
  pre.before(shell);
  shell.append(bar);
  if (graphSection) shell.append(graphSection);
  shell.append(pre);
}

// Active heading ScrollSpy for the right-hand "On this page" rail.
const tocLinks = [...document.querySelectorAll(".toc a")];
if (tocLinks.length && "IntersectionObserver" in window) {
  const byId = new Map(tocLinks.map((a) => [a.getAttribute("href")?.slice(1), a]));
  const targets = [...byId.keys()].map((id) => document.getElementById(id)).filter(Boolean);
  let activeLink = tocLinks[0];
  activeLink?.classList.add("active");
  const observer = new IntersectionObserver(
    (entries) => {
      for (const entry of entries) {
        if (entry.isIntersecting) {
          const next = byId.get(entry.target.id);
          if (next && next !== activeLink) {
            activeLink?.classList.remove("active");
            next.classList.add("active");
            activeLink = next;
          }
        }
      }
    },
    { rootMargin: "-72px 0px -70% 0px", threshold: 0 },
  );
  for (const el of targets) observer.observe(el);
}

// Progressive native <dialog> lightbox for screenshots (preserves <a href> without JS).
const lightboxLinks = [...document.querySelectorAll('a[data-lightbox="true"]')];
if (lightboxLinks.length && typeof HTMLDialogElement !== "undefined") {
  let dialog = null;

  function openLightbox(href, alt) {
    if (!dialog) {
      dialog = element("dialog", null, "lightbox");
      dialog.addEventListener("click", (event) => {
        if (event.target === dialog) dialog.close();
      });
      dialog.addEventListener("close", () => {
        dialog?.replaceChildren();
      });
      document.body.append(dialog);
    }
    const img = element("img");
    img.src = href;
    img.alt = alt;
    const bar = element("div", null, "lightbox-bar");
    const caption = element("span", alt);
    const closeBtn = element("button", "Close");
    closeBtn.type = "button";
    closeBtn.addEventListener("click", () => dialog.close());
    bar.append(caption, closeBtn);
    dialog.replaceChildren(img, bar);
    dialog.showModal();
  }

  for (const link of lightboxLinks) {
    link.addEventListener("click", (event) => {
      if (event.metaKey || event.ctrlKey || event.shiftKey) return;
      event.preventDefault();
      const thumb = link.querySelector("img");
      openLightbox(link.href, thumb?.alt ?? "");
    });
  }
}

// Keep active sidebar link scrolled into view.
const current = document.querySelector('#topics a[aria-current="page"]');
const nav = document.querySelector("#topics");
if (current && nav && current.offsetTop + current.offsetHeight > nav.clientHeight) {
  let heading = current.previousElementSibling;
  while (heading?.localName === "a") heading = heading.previousElementSibling;
  nav.scrollTop = (heading ?? current).offsetTop - 28;
}
