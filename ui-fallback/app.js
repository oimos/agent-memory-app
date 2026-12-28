// CCMEM no-build fallback UI. All server data is rendered via text nodes only; no HTML parsing of server data.
"use strict";
const PAGES = [
  ["overview", "Overview"], ["retrieval", "Retrieval"], ["memory", "Memory Explorer"],
  ["usage", "Token & Budget"], ["health", "System Health"], ["evaluations", "Evaluation & Improvement"], ["exports", "Exports"],
];
const $ = (id) => document.getElementById(id);
function el(tag, attrs, ...kids) {
  const e = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs || {})) {
    if (k === "class") e.className = v; else if (k === "style") e.style.cssText = v; else e.setAttribute(k, v);
  }
  for (const k of kids) if (k != null) e.append(k instanceof Node ? k : document.createTextNode(String(k)));
  return e;
}
async function api(path) {
  const r = await fetch(path, { credentials: "same-origin", headers: { Accept: "application/json" } });
  let body = null;
  try { body = await r.json(); } catch { /* ignore */ }
  if (!r.ok || !body || body.ok !== true) throw new Error((body && body.error && body.error.message) || ("HTTP " + r.status));
  return body.data;
}
function scalar(v) {
  if (v === null || v === undefined) return el("span", { class: "muted" }, "unknown");
  if (typeof v === "number") return Number.isInteger(v) ? String(v) : v.toFixed(3);
  return String(v);
}
function render(v, depth) {
  depth = depth || 0;
  if (Array.isArray(v)) {
    if (v.length === 0) return el("p", { class: "muted" }, "no data");
    if (v.every((x) => x && typeof x === "object" && !Array.isArray(x))) {
      const cols = [...new Set(v.flatMap((x) => Object.keys(x)))];
      const t = el("table", {}, el("tr", {}, ...cols.map((c) => el("th", {}, c))));
      for (const row of v) t.append(el("tr", {}, ...cols.map((c) => cell(row[c], depth))));
      return t;
    }
    return el("span", { class: "wrap" }, v.map((x) => (typeof x === "object" ? JSON.stringify(x) : String(x))).join(", "));
  }
  if (v && typeof v === "object") {
    const t = el("table", {});
    for (const [k, x] of Object.entries(v)) t.append(el("tr", {}, el("th", {}, k), cell(x, depth)));
    return t;
  }
  return el("span", {}, scalar(v));
}
function cell(x, depth) {
  if (x && typeof x === "object") return el("td", {}, depth > 2 ? el("code", { class: "wrap" }, JSON.stringify(x)) : render(x, depth + 1));
  return el("td", { class: typeof x === "number" ? "num" : "wrap" }, scalar(x));
}
function bars(rows, key, label) {
  const max = Math.max(1, ...rows.map((r) => r[key] || 0));
  const t = el("table", {}, el("tr", {}, el("th", {}, "date"), el("th", {}, label), el("th", {}, "")));
  for (const r of rows) t.append(el("tr", {}, el("td", {}, r.date), el("td", { class: "num" }, scalar(r[key])), el("td", {}, el("span", { class: "bar", style: "width:" + Math.round((200 * (r[key] || 0)) / max) + "px" }))));
  return t;
}
const state = { project: null, page: "overview", cursor: null, layer: "L0" };
function qs(extra) {
  const p = new URLSearchParams();
  if ($("from").value) p.set("from", $("from").value);
  if ($("to").value) p.set("to", $("to").value);
  for (const [k, v] of Object.entries(extra || {})) if (v != null && v !== "") p.set(k, v);
  const s = p.toString();
  return s ? "?" + s : "";
}
function navRender() {
  const n = $("nav"); n.replaceChildren();
  for (const [id, name] of PAGES) {
    const a = el("a", { href: "#" + id, class: id === state.page ? "active" : "" }, name);
    n.append(a);
  }
}
async function show() {
  const main = $("main");
  navRender();
  if (!state.project) { main.replaceChildren(el("p", { class: "muted" }, "No enrolled projects.")); return; }
  main.replaceChildren(el("p", { class: "muted" }, "Loading…"));
  const base = "/api/v1/projects/" + encodeURIComponent(state.project) + "/";
  try {
    const out = [el("h2", {}, PAGES.find((p) => p[0] === state.page)[1])];
    if (state.page === "memory") {
      const sel = el("select", { id: "layer" }, ...["L0", "working_sets", "L1", "L2"].map((l) => { const o = el("option", { value: l }, l); if (l === state.layer) o.selected = true; return o; }));
      const q = el("input", { id: "mq", type: "search", placeholder: "filter (substring)", maxlength: "200" });
      const s = el("input", { id: "sq", type: "search", placeholder: "search (explicit, human)", maxlength: "200" });
      const go = el("button", { type: "button" }, "Filter");
      const sgo = el("button", { type: "button" }, "Search");
      const res = el("div", {});
      go.addEventListener("click", async () => { state.layer = sel.value; res.replaceChildren(render(await api(base + "memory" + qs({ layer: sel.value, query: q.value })))); });
      sgo.addEventListener("click", async () => { if (s.value.trim()) res.replaceChildren(render(await api(base + "search" + qs({ q: s.value })))); });
      out.push(el("div", {}, sel, " ", q, " ", go, " · ", s, " ", sgo), res);
      res.append(render(await api(base + "memory" + qs({ layer: state.layer }))));
    } else {
      const d = await api(base + state.page + qs(state.page === "retrieval" || state.page === "evaluations" ? { cursor: state.cursor } : {}));
      if (state.page === "overview" && Array.isArray(d.retrieval_trend) && d.retrieval_trend.length) {
        out.push(el("h3", {}, "Searches by day (chart + table)"), bars(d.retrieval_trend, "search", "searches"));
      }
      out.push(render(d));
      if (d && d.next_cursor) {
        const b = el("button", { type: "button" }, "Next page");
        b.addEventListener("click", () => { state.cursor = d.next_cursor; show(); });
        out.push(b);
      }
    }
    main.replaceChildren(...out);
  } catch (e) {
    main.replaceChildren(el("p", { class: "err" }, "Error: " + e.message));
  }
}
async function init() {
  try {
    const projects = await api("/api/v1/projects");
    const sel = $("project");
    for (const p of projects) sel.append(el("option", { value: p.id }, p.name ? p.name + " (" + p.id + ")" : p.id));
    state.project = projects.length ? projects[0].id : null;
    sel.addEventListener("change", () => { state.project = sel.value; state.cursor = null; show(); });
  } catch (e) {
    $("main").replaceChildren(el("p", { class: "err" }, "Error: " + e.message));
    return;
  }
  $("apply").addEventListener("click", () => { state.cursor = null; show(); });
  window.addEventListener("hashchange", () => { state.page = (location.hash || "#overview").slice(1); state.cursor = null; show(); });
  state.page = PAGES.some((p) => p[0] === (location.hash || "").slice(1)) ? location.hash.slice(1) : "overview";
  show();
}
document.addEventListener("DOMContentLoaded", init);
