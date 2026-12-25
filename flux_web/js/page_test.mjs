// Runs the counter and the to-do list on `flux_web.wasm` in Node, with a
// stand-in for the browser's document, presses and types. Called by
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
  value = "";
  checked = false;
  constructor(tag, ownerDocument) {
    Object.assign(this, { tag, ownerDocument, tagName: tag.toUpperCase() });
  }
  get type() {
    return this.attributes.get("type");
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
    const show = view(root, {
      click: (id) => page.click(id),
      input: (id, text) => page.input(id, text),
    });
    page = await start(
      await WebAssembly.compile(fs.readFileSync(wasm)),
      fs.readFileSync(path.join(dir, "app.flxc")),
      { write: (_toErr, text) => written.push(text), show, done: (status, error) => ends.push([status, error]) },
    );
    const press = (element) => {
      if (element.type === "checkbox") element.checked = !element.checked;
      root.on_click({ target: element });
    };
    const type = (element, text) => {
      element.value = text;
      root.on_input({ target: element });
    };
    return { root, written, ends, press, type };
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

const todo = await load(fileURLToPath(new URL("../programs/pages/todo.fl", import.meta.url)));
const [, form, list, filters, footer] = todo.root.children[0].children;
const [draft, add] = form.children;
const titles = () => list.children.map((row) => row.children[1].value);
const boxes = () => list.children.map((row) => row.children[0].checked);
const enter = (title) => {
  todo.type(draft, title);
  assert.equal(draft.value, title);
  todo.press(add);
};
["one", "  ", "два 🎉", "three"].forEach(enter);
assert.equal(draft.value, "", "the program emptied the field");
assert.deepEqual(titles(), ["one", "два 🎉", "three"]);
const second = list.children[1];
todo.press(second.children[0]);
assert.deepEqual(boxes(), [false, true, false]);
assert.ok(`${footer}`.includes("2 left"));
todo.press(filters.children[1]);
assert.deepEqual(titles(), ["one", "three"]);
todo.press(filters.children[0]);
assert.deepEqual([titles(), boxes()], [["one", "два 🎉", "three"], [false, true, false]]);
todo.type(list.children[2].children[1], "3");
const third = list.children[2];
todo.press(list.children[0].children[2]);
assert.equal(list.children[1], third, "a row stays itself when another goes");
todo.press(footer.children[1]);
assert.deepEqual([titles(), boxes()], [["3"], [false]]);
assert.ok(todo.ends.every(([status, error]) => status === 0 && error === null));

const dir = fs.mkdtempSync(path.join(os.tmpdir(), "flux-fields-"));
try {
  fs.writeFileSync(
    path.join(dir, "main.fl"),
    `import web { Element, column, input, checkbox }
event Digits(value: String)
event Never
let mut digits = "1"
on Digits(value) { if value.parse_int().is_ok() { digits = value } }
derived page: Element = column([input(digits, Digits()), checkbox(true, Never()), checkbox(false, Never())])
`,
  );
  const fields = await load(path.join(dir, "main.fl"));
  const [number, on, off] = fields.root.children[0].children;
  fields.type(number, "12");
  fields.type(number, "12x");
  assert.equal(number.value, "12", "what the program did not take is gone");
  fields.press(on);
  fields.press(off);
  assert.deepEqual([on.checked, off.checked], [true, false]);
} finally {
  fs.rmSync(dir, { recursive: true, force: true });
}
console.log("the counter and the to-do list work on a stand-in page");
