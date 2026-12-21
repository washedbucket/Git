// The whole page, as one ES module with no dependencies. It talks to the Rust side only through
// `window.__TAURI__.core.invoke`, with the commands defined in `app/src/ipc.rs`. The graph code matches the
// Cascade app (`gitLanes`, `gitGraphSvg`) and the page its Source control view.

const invoke = window.__TAURI__.core.invoke;
const $ = (s) => document.querySelector(s);
const esc = (s) => String(s ?? "").replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" })[c]);

const G = { repo: null, status: null, graph: null, diff: null, diffOf: null, sel: null, show: null, message: "", busy: "" };
const ROW = 34;
const LANE = 16;

// Walks the commits in order (newest first) and keeps an array of lanes, each holding the id of the commit it waits for.
// A commit takes the lane that waits for it, or a free one; the lane then waits for its first parent. Every further
// parent (a merge) gets a lane too. Each row records the lanes before and after, its column and its merge columns.
export function gitLanes(commits) {
  const lanes = [];
  const rows = [];
  const slot = () => {
    const i = lanes.indexOf(null);
    return i < 0 ? lanes.push(null) - 1 : i;
  };
  for (const c of commits) {
    const before = lanes.slice();
    let col = lanes.indexOf(c.id);
    if (col < 0) col = slot();
    lanes.forEach((v, k) => {
      if (v === c.id && k !== col) lanes[k] = null;
    });
    lanes[col] = c.parents[0] || null;
    const merges = [];
    for (const p of c.parents.slice(1)) {
      let k = lanes.indexOf(p);
      if (k < 0) {
        k = slot();
        lanes[k] = p;
      }
      merges.push(k);
    }
    rows.push({ col, before, after: lanes.slice(), merges });
  }
  return rows;
}

// Draws one SVG for the whole history: for each row, one path per live lane (straight, or a cubic curve when the lane
// moves column) and one circle per commit. Lane colours are shades of the text colour, so the graph follows the theme.
// The current commit is a larger filled dot. Rows are 34 px high and lanes 16 px apart.
export function gitGraphSvg(commits, rows, current) {
  const width = Math.max(1, ...rows.map((r) => r.after.length), ...rows.map((r) => r.col + 1)) * LANE + 8;
  const x = (k) => 8 + k * LANE;
  const y = (i) => i * ROW + ROW / 2;
  const shade = (k) => `color-mix(in srgb, var(--text) ${[90, 60, 75, 45, 82, 52][k % 6]}%, transparent)`;
  let paths = "";
  let dots = "";
  rows.forEach((r, i) => {
    const next = commits[i + 1];
    r.after.forEach((v, k) => {
      if (!v) return;
      const fresh = r.before[k] !== v || r.before[k] === commits[i].id || k === r.col || r.merges.includes(k);
      const from = fresh && (k === r.col || r.merges.includes(k)) ? r.col : k;
      const to = next && v === next.id ? rows[i + 1].col : k;
      const y1 = y(i);
      const y2 = next ? y(i + 1) : y(i) + ROW / 2;
      const d = from === to ? `M${x(from)} ${y1}V${y2}` : `M${x(from)} ${y1}C${x(from)} ${y1 + ROW * 0.6} ${x(to)} ${y2 - ROW * 0.6} ${x(to)} ${y2}`;
      paths += `<path d="${d}" stroke="${shade(to)}" />`;
    });
    const head = commits[i].id === current;
    dots += `<circle cx="${x(r.col)}" cy="${y(i)}" r="${head ? 5.5 : 4}" fill="${head ? "var(--text)" : "var(--panel)"}" stroke="${shade(r.col)}" stroke-width="2" />`;
  });
  const height = commits.length * ROW;
  return `<svg class="gv-svg" width="${width}" height="${height}" viewBox="0 0 ${width} ${height}"><g fill="none" stroke-width="2" stroke-linecap="round">${paths}</g>${dots}</svg>`;
}

const diffHtml = (text) =>
  esc(text)
    .split("\n")
    .map((l) => (l.startsWith("+") && !l.startsWith("+++") ? `<span class="add">${l}</span>` : l.startsWith("-") && !l.startsWith("---") ? `<span class="del">${l}</span>` : l.startsWith("@@") ? `<span class="hunk">${l}</span>` : l))
    .join("\n");

const ago = (iso) => {
  const t = Date.parse(iso);
  if (!t) return esc(iso || "");
  const s = (Date.now() - t) / 1000;
  const rtf = new Intl.RelativeTimeFormat(undefined, { numeric: "auto" });
  for (const [n, u] of [[31536000, "year"], [2592000, "month"], [604800, "week"], [86400, "day"], [3600, "hour"], [60, "minute"]]) {
    if (s >= n) return rtf.format(-Math.floor(s / n), u);
  }
  return rtf.format(0, "second");
};

function note(text, error) {
  const el = $("#note");
  el.hidden = !text;
  el.className = error ? "error" : "";
  el.textContent = text || "";
}

const fail = (e) => note(String((e && e.message) || e), true);

async function load() {
  if (!G.repo) return;
  try {
    const [status, graph] = await Promise.all([invoke("git_status"), invoke("git_graph", { limit: 400 })]);
    Object.assign(G, { status, graph });
  } catch (e) {
    fail(e);
  }
  // Rebuilds the page from `G`. Left: local branches (click to switch), remote branches, tags and a "+" for a new branch.
  // Middle: the graph with one row per commit: labels, subject, author, relative time and short id; clicking a row loads
  // `git_show`. Right: either the selected commit (author, date, id, file count, totals and the patch) or the working
  // changes: staged and unstaged lists with stage or unstage buttons per file and for all, the commit box, and the diff of
  // the last clicked file. Scroll positions of the graph and the right panel are kept across repaints.
  //
  // Actions:
  //
  // `busy(label, work)` shows the label, repaints with controls disabled, runs the command, shows its text result or error
  // in the message strip and reloads status and graph. Everything that changes the repository goes through it: switch,
  // create branch, stage, unstage, commit, fetch, pull and push. Commit needs a message and clears it on success. Fetch,
  // pull and push use the remote `origin`.
  //
  // Startup:
  //
  // Calls `initial_repo`: the repository given on the command line, or the one remembered from the last run. If there is
  // none the page shows an Open folder button.
  paint();
}

async function busy(label, work) {
  G.busy = label;
  note(`${label}...`);
  paint();
  try {
    const out = await work();
    note(typeof out === "string" ? out.trim() : "");
  } catch (e) {
    fail(e);
  } finally {
    G.busy = "";
    await load();
  }
}

function paintTop() {
  const st = G.status;
  const name = G.repo ? G.repo.split(/[\\/]/).filter(Boolean).pop() : "";
  let where = G.repo ? `<b>${esc(name)}</b>` : "No repository";
  if (st) {
    where += `<small>${st.branch ? `On ${esc(st.branch)}` : "Detached HEAD"}${st.upstream ? ` | tracking ${esc(st.upstream)}${st.ahead ? ` | ${st.ahead} ahead` : ""}${st.behind ? ` | ${st.behind} behind` : ""}` : ""}</small>`;
  }
  $("#where").innerHTML = where;
  $("#where").title = G.repo || "";
  const locals = G.graph ? G.graph.tips.filter((t) => !t.remote && !t.tag) : [];
  const sw = $("#switcher");
  sw.innerHTML = locals.map((t) => `<option value="${esc(t.name)}"${t.current ? " selected" : ""}>${esc(t.name)}</option>`).join("");
  sw.disabled = !!G.busy || locals.length < 2;
  document.querySelectorAll("[data-remote]").forEach((b) => (b.disabled = !G.repo || !!G.busy));
  $("#open").disabled = !!G.busy;
}

function paint() {
  paintTop();
  const body = $("#body");
  const st = G.status;
  const gr = G.graph;
  if (!G.repo) {
    body.innerHTML = `<div class="empty"><div><p>Open a folder that holds a git repository.</p><button class="btn primary" data-open>Open folder</button></div></div>`;
    return;
  }
  if (!st || !gr) {
    body.innerHTML = `<div class="empty">Loading...</div>`;
    return;
  }
  const keep = { left: body.querySelector(".graph")?.scrollTop, right: body.querySelector(".right")?.scrollTop };
  const tipsAt = {};
  gr.tips.forEach((t) => (tipsAt[t.id] = tipsAt[t.id] || []).push(t));
  const branchBtn = (t) => `<button class="br${t.current ? " on" : ""}" ${t.remote ? "" : `data-switch="${esc(t.name)}"`} title="${t.remote ? "Remote branch" : t.current ? "Current branch" : "Switch to this branch"}"><span>${esc(t.name)}</span>${t.ahead ? `<em title="${t.ahead} commits not on the current branch">+${t.ahead}</em>` : ""}${t.behind ? `<em title="${t.behind} commits the current branch lacks">-${t.behind}</em>` : ""}</button>`;
  const local = gr.tips.filter((t) => !t.remote && !t.tag);
  const remote = gr.tips.filter((t) => t.remote);
  const tags = gr.tips.filter((t) => t.tag);
  const rows = gitLanes(gr.commits);
  const pad = Math.max(1, ...rows.map((r) => Math.max(r.after.length, r.col + 1))) * LANE + 18;
  const list = gr.commits
    .map((c) => `<div class="row${G.sel === c.id ? " on" : ""}" data-commit="${c.id}" style="padding-left:${pad}px">${(tipsAt[c.id] || []).map((t) => `<span class="tip${t.current ? " on" : ""}${t.remote ? " remote" : ""}${t.tag ? " tag" : ""}">${esc(t.name)}</span>`).join("")}<span class="sub">${esc(c.subject)}</span><span class="meta">${esc(c.author)} | ${ago(c.date)}</span><code>${c.id.slice(0, 7)}</code></div>`)
    .join("");
  const staged = st.files.filter((f) => f.staged !== "." && !f.untracked);
  const changed = st.files.filter((f) => f.changed !== "." || f.untracked);
  const file = (f, on) => {
    const letter = on ? f.staged : f.untracked ? "?" : f.changed;
    return `<div class="file"><span class="tag ${f.untracked && !on ? "A" : letter}">${esc(letter)}</span><code title="${esc(f.path)}" data-diff="${esc(f.path)}" data-staged="${on ? 1 : 0}">${esc(f.path)}</code><button class="icon" data-${on ? "unstage" : "stage"}="${esc(f.path)}" title="${on ? "Unstage" : "Stage"}">${on ? "&minus;" : "+"}</button></div>`;
  };
  let right;
  if (G.sel) {
    const c = gr.commits.find((x) => x.id === G.sel) || { subject: "", author: "", date: "", id: G.sel, parents: [] };
    const sh = G.show;
    right = `<div class="head"><b>${esc(c.subject)}</b><button class="icon" data-unsel title="Back to the working changes">&times;</button></div>
<div class="kv"><span>${esc(c.author)}</span><span>${ago(c.date)}</span><span><code>${c.id.slice(0, 10)}</code></span>${c.parents.length > 1 ? `<span>Merge of ${c.parents.length}</span>` : ""}</div>
${sh === null ? `<p class="hint">Loading...</p>` : `<div class="kv"><span>${sh.files.length} file${sh.files.length === 1 ? "" : "s"}</span><span>+${sh.added}</span><span>&minus;${sh.removed}</span></div><div class="rs-pre">${diffHtml(sh.text) || "No difference."}</div>`}`;
  } else {
    const none = !!G.busy || !staged.length;
    right = `<div class="head"><b>Working changes</b></div>
<div class="sec">Staged (${staged.length})${staged.length ? `<button class="btn sm" data-unstage-all>Unstage all</button>` : ""}</div><div class="files">${staged.map((f) => file(f, true)).join("") || `<p class="hint">Nothing staged.</p>`}</div>
<div class="sec">Changes (${changed.length})${changed.length ? `<button class="btn sm" data-stage-all>Stage all</button>` : ""}</div><div class="files">${changed.map((f) => file(f, false)).join("") || `<p class="hint">The working tree is clean.</p>`}</div>
<textarea id="message" rows="3" placeholder="Commit message">${esc(G.message)}</textarea>
<div class="actions"><button class="btn primary" data-commit-now ${none ? "disabled" : ""}>Commit</button></div>
${G.diff !== null ? `<div class="sec">${esc(G.diffOf)}</div><div class="rs-pre">${diffHtml(G.diff) || "No difference."}</div>` : ""}`;
  }
  body.innerHTML = `<div class="gv${G.busy ? " busy" : ""}">
<aside class="col side"><div class="sec">Branches <button class="icon" data-new title="New branch">+</button></div>${local.map(branchBtn).join("") || `<p class="hint">No branches yet.</p>`}${remote.length ? `<div class="sec">Remote</div>${remote.map(branchBtn).join("")}` : ""}${tags.length ? `<div class="sec">Tags</div>${tags.map((t) => `<div class="br"><span>${esc(t.name)}</span></div>`).join("")}` : ""}</aside>
<section class="col graph">${gr.commits.length ? `<div class="scroll">${gitGraphSvg(gr.commits, rows, gr.head)}${list}</div>` : `<p class="hint" style="padding:12px">No commits yet.</p>`}</section>
<aside class="col right">${right}</aside>
</div>`;
  if (keep.left) body.querySelector(".graph").scrollTop = keep.left;
  if (keep.right) body.querySelector(".right").scrollTop = keep.right;
}

async function openRepo(path) {
  G.sel = null;
  G.show = null;
  G.diff = null;
  G.status = null;
  G.graph = null;
  G.repo = path;
  note("");
  paint();
  await load();
}

async function pick() {
  try {
    const path = await invoke("pick_folder");
    if (path) await openRepo(path);
  } catch (e) {
    fail(e);
  }
}

document.addEventListener("input", (e) => {
  if (e.target.id === "message") G.message = e.target.value;
});

$("#switcher").addEventListener("change", (e) => {
  busy("Switching branch", () => invoke("git_switch", { branch: e.target.value, create: false }));
});

document.addEventListener("click", async (e) => {
  const t = e.target.closest("[data-open],#open,[data-remote],[data-diff],[data-stage],[data-unstage],[data-stage-all],[data-unstage-all],[data-commit-now],[data-switch],[data-new],[data-commit],[data-unsel]");
  if (!t || G.busy) return;
  const d = t.dataset;
  const files = (G.status && G.status.files) || [];
  if (t.id === "open" || "open" in d) return pick();
  if (d.remote) return busy({ fetch: "Fetching", pull: "Pulling", push: "Pushing" }[d.remote], () => invoke("git_remote", { action: d.remote, remote: "origin" }).then((o) => o || "Done"));
  if (d.commit) {
    G.sel = d.commit;
    G.show = null;
    paint();
    try {
      G.show = await invoke("git_show", { id: d.commit });
    } catch (err) {
      fail(err);
      G.sel = null;
    }
    return paint();
  }
  if ("unsel" in d) {
    G.sel = null;
    G.show = null;
    return paint();
  }
  if (d.switch) return t.classList.contains("on") ? undefined : busy("Switching branch", () => invoke("git_switch", { branch: d.switch, create: false }));
  if ("new" in d) {
    const branch = (prompt("New branch name") || "").trim();
    return branch ? busy("Creating the branch", () => invoke("git_switch", { branch, create: true })) : undefined;
  }
  if (d.diff) {
    try {
      const r = await invoke("git_diff", { staged: d.staged === "1", path: d.diff });
      G.diff = r.text;
      G.diffOf = d.diff;
    } catch (err) {
      fail(err);
    }
    return paint();
  }
  if (d.stage) return busy("Staging", () => invoke("git_stage", { paths: [d.stage] }));
  if (d.unstage) return busy("Unstaging", () => invoke("git_unstage", { paths: [d.unstage] }));
  if ("stageAll" in d) return busy("Staging", () => invoke("git_stage", { paths: files.filter((f) => f.changed !== "." || f.untracked).map((f) => f.path) }));
  if ("unstageAll" in d) return busy("Unstaging", () => invoke("git_unstage", { paths: files.filter((f) => f.staged !== ".").map((f) => f.path) }));
  if ("commitNow" in d) {
    if (!G.message.trim()) return note("Write a commit message first", true);
    return busy("Committing", async () => {
      const id = await invoke("git_commit", { message: G.message });
      G.message = "";
      G.diff = null;
      return `Committed ${id.slice(0, 7)}`;
    });
  }
});

(async () => {
  paint();
  try {
    const path = await invoke("initial_repo");
    if (path) await openRepo(path);
  } catch (e) {
    fail(e);
  }
})();
