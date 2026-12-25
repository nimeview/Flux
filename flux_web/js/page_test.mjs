// Runs the counter on `flux_web.wasm` in Node, with a stand-in for the
// browser's document, and presses its buttons. Called by
// scripts/check-web.sh:  node page_test.mjs FLUX WASM
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { start, view } from "./flux.js";

const [flux, wasm] = process.argv.slice(2);

/// As much of a browser's element as `view` uses.
class Element {
  attributes = new Map();
  children = [];
  parentElement = null;
  #text = "";
  constructor(tag, ownerDocument) {
    Object.assign(this, { tag, ownerDocument });
  }
  set textContent(text) {
    for (const child of [...this.children]) child.remove();
    this.#text = text;
  }
  setAttribute(name, value) {
    this.attributes.set(name, value);
  }
  removeAttribute(name) {
    this.attributes.delete(name);
  }
  remove() {
    const siblings = this.parentElement?.children;
    siblings?.splice(siblings.indexOf(this), 1);
    this.parentElement = null;
  }
  insertBefore(child, before) {
    child.remove();
    const at = before ? this.children.indexOf(before) : this.children.length;
    assert.ok(at >= 0, "the element to go before is not here");
    this.children.splice(at, 0, child);
    child.parentElement = this;
  }
  addEventListener(name, listener) {
    this[`on_${name}`] = listener;
  }
  toString() {
    const attributes = [...this.attributes].sort().map(([name, value]) => ` ${name}="${value}"`);
    return `<${this.tag}${attributes.join("")}>${this.#text}${this.children.join("")}</${this.tag}>`;
  }
}

const document = { activeElement: null, createElement: (tag) => new Element(tag, document) };

const load = async (source) => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "flux-page-"));
  try {
    const env = { ...process.env, FLUX_WEB_RUNTIME: path.resolve(wasm) };
    execFileSync(flux, ["build", "--target", "web", source, "--out", dir], { env });
    const root = document.createElement("main");
    let page;
    const written = [];
    const ends = [];
    const show = view(root, (id) => page.click(id));
    page = await start(
      await WebAssembly.compile(fs.readFileSync(wasm)),
      fs.readFileSync(path.join(dir, "app.flxc")),
      { write: (_toErr, text) => written.push(text), show, done: (status, error) => ends.push([status, error]) },
    );
    return { root, written, ends, press: (element) => root.on_click({ target: element }) };
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
};

const counter = await load(fileURLToPath(new URL("../programs/pages/counter.fl", import.meta.url)));
const drawn = (count, name, mood) =>
  `<main><div class="column"><h1>Count: ${count}</h1><div class="row">` +
  ["-", "+", "Reset"].map((label) => `<button type="button">${label}</button>`).join("") +
  `</div><span class="${name}">${mood}</span></div></main>`;
const [heading, buttons] = counter.root.children[0].children;
const [less, more, reset] = buttons.children;
assert.equal(`${counter.root}`, drawn(0, "ok", "fine"));
counter.press(more);
counter.press(more);
assert.equal(`${counter.root}`, drawn(2, "ok", "fine"));
counter.press(reset);
counter.press(less);
assert.equal(`${counter.root}`, drawn(-1, "low", "below zero"));
counter.press(heading);
assert.equal(`${counter.root}`, drawn(-1, "low", "below zero"));
assert.equal(counter.root.children[0].children[0], heading, "the same elements stay");
assert.deepEqual(counter.written, []);
assert.ok(counter.ends.every(([status, error]) => status === 0 && error === null));
console.log("the counter works on a stand-in page");
