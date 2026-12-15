// All content and examples remain readable without JavaScript.
const menu = document.querySelector("#menu");
const search = document.querySelector('input[type="search"]');
const results = document.querySelector("#results");
function toggleMenu(open) {
  menu.setAttribute("aria-expanded", String(open));
  document.body.classList.toggle("open", open);
}
menu.addEventListener("click", () => toggleMenu(menu.getAttribute("aria-expanded") !== "true"));

function element(tag, text, className) {
  const node = document.createElement(tag);
  if (text) node.textContent = text;
  if (className) node.className = className;
  return node;
}

function findSections() {
  const query = search.value.trim().toLowerCase();
  results.replaceChildren();
  results.hidden = !query;
  if (!query) return;
  const terms = query.split(/\s+/);
  const matches = [];
  for (const entry of window.manualSections) {
    const heading = entry.heading.toLowerCase();
    const text = `${heading} ${entry.text.toLowerCase()}`;
    if (terms.every((term) => text.includes(term))) {
      const score = heading.includes(query) ? 2 : text.includes(query) ? 1 : 0;
      matches.push({ entry, score });
    }
  }
  matches.sort((a, b) => b.score - a.score);
  for (const { entry } of matches.slice(0, 10)) {
    const link = element("a", entry.heading);
    link.href = document.body.dataset.root + entry.link;
    if (entry.title !== entry.heading) link.append(element("small", entry.title));
    link.addEventListener("click", () => {
      results.hidden = true;
      search.value = "";
      toggleMenu(false);
    });
    results.append(link);
  }
  if (!matches.length) results.append(element("p", "No matches. Try a shorter phrase."));
}
search.addEventListener("input", findSections);
search.addEventListener("focus", findSections);
document.addEventListener("click", (event) => {
  if (!event.target.closest('[role="search"]')) results.hidden = true;
  if (!event.target.closest("nav, #menu")) toggleMenu(false);
});
document.addEventListener("keydown", (event) => {
  if (event.key === "Escape") {
    if (!results.hidden) {
      search.focus();
      results.hidden = true;
    } else if (document.body.classList.contains("open")) {
      toggleMenu(false);
      menu.focus();
    }
  }
  if (event.key === "/" && !event.metaKey && !event.ctrlKey && event.target !== search) {
    event.preventDefault();
    search.focus();
  }
  if (results.hidden || !event.target.closest('[role="search"]')) return;
  if (event.key === "Enter" && event.target === search) results.querySelector("a")?.click();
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

// Both explorers use the rows in the manual, so GitHub and the offline reader agree.
function explorer(table) {
  const patches = table.dataset.explore === "Patch";
  const rows = [...table.tBodies[0].rows].map((row) =>
    [...row.cells].map((cell) => cell.textContent),
  );
  const panel = element("section", null, "explorer");
  const choices = element("div", null, "choices");
  choices.setAttribute("role", "group");
  choices.setAttribute("aria-label", patches ? "Compare patches" : "Choose a depth");
  const output = element("div");
  output.id = patches ? "outcome" : "route";
  output.setAttribute("aria-live", "polite");
  panel.append(choices, output);
  function choose(index) {
    for (const [n, button] of [...choices.children].entries()) {
      button.setAttribute("aria-pressed", String(n === index));
    }
    const [, condition, charge, verdict, action] = rows[index];
    const track = element("ol", null, "track");
    output.replaceChildren(track);
    if (patches) {
      panel.dataset.result = index === 0 ? "blocked" : "review";
      for (const [label, value] of [
        ["Agent patch", condition],
        ["Shipping at $50", charge],
        [`Test ${verdict.toLowerCase()}`, action],
      ]) {
        const node = element("li");
        node.append(element("small", label), element("strong", value));
        track.append(node);
      }
    } else {
      for (const name of condition.split("→")) track.append(element("li", name.trim()));
      output.append(element("p", charge));
    }
  }
  for (const [index, [label]] of rows.entries()) {
    const button = element("button", label);
    button.setAttribute("aria-controls", output.id);
    button.addEventListener("click", () => choose(index));
    choices.append(button);
  }
  choose(0);
  table.parentElement.replaceWith(panel);
}
for (const table of document.querySelectorAll("table[data-explore]")) explorer(table);

for (const pre of document.querySelectorAll("pre")) {
  const code = pre.querySelector("code");
  const source = code.textContent;
  const bar = element("div", null, "codebar");
  const copy = element("button", "Copy");
  copy.setAttribute("aria-label", "Copy code");
  copy.addEventListener("click", async () => {
    try {
      await navigator.clipboard.writeText(source);
      copy.textContent = "Copied";
    } catch {
      window.getSelection().selectAllChildren(code);
      copy.textContent = "Selected";
    }
    setTimeout(() => {
      copy.textContent = "Copy";
    }, 2000);
  });
  const steps = element("div", null, "steps");
  if (code.dataset.steps) {
    for (const { name, kind, start, end } of JSON.parse(code.dataset.steps)) {
      const button = element("button", `${name} · ${kind}`);
      button.setAttribute("aria-pressed", "false");
      button.addEventListener("click", () => {
        const active = button.getAttribute("aria-pressed") !== "true";
        for (const other of steps.children)
          other.setAttribute("aria-pressed", String(active && other === button));
        code.replaceChildren(source);
        if (active) {
          const mark = element("mark", source.slice(start, end));
          code.replaceChildren(source.slice(0, start), mark, source.slice(end));
          mark.scrollIntoView({ block: "nearest" });
        }
      });
      steps.append(button);
    }
  } else steps.textContent = code.className.replace("language-", "") || "text";
  bar.append(steps, copy);
  pre.before(bar);
}

const current = document.querySelector('nav a[aria-current="page"]');
const nav = document.querySelector("nav");
if (current.offsetTop + current.offsetHeight > nav.clientHeight) {
  let heading = current.previousElementSibling;
  while (heading?.localName === "a") heading = heading.previousElementSibling;
  nav.scrollTop = (heading ?? current).offsetTop - 32;
}
