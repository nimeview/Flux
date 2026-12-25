// Runs a compiled Flux program on `flux_web.wasm`. In a browser this file
// starts `app.flxc` from its own folder; `flux build --target web` writes it
// there.

const decoder = new TextDecoder();
const encoder = new TextEncoder();

// `flux run` makes its stack longer as needed; a browser's cannot grow.
const STACK_FULL =
  "runtime error: call depth limit exceeded (events and callbacks nested deeper than a browser allows)";

/// Starts `program` (bytes) on the compiled `module`. `write(toErr, text)`
/// receives what the program prints, and `show(changes)` what to change on
/// its page (see `view`). `done(status, error)` is called when nothing is
/// left to do until the next press; `error` says why, if the program failed.
export async function start(module, program, { write, show, done }) {
  let wasm;
  const bytes = (at, len) => new Uint8Array(wasm.memory.buffer, at, len);
  const imports = {
    unix_ms: () => Date.now(),
    since_start_ms: () => performance.now(),
    write: (toErr, at, len) => write(toErr !== 0, decoder.decode(bytes(at, len))),
  };
  wasm = (await WebAssembly.instantiate(module, { flux: imports })).exports;
  const text = () => decoder.decode(bytes(wasm.flux_text(), wasm.flux_text_len()));

  // Calls into the program. One that breaks off (the browser's stack is full,
  // or Flux has a bug) leaves the program in the middle of something, so
  // nothing of it runs after that.
  let broken = null;
  const call = (work, otherwise) => {
    if (broken) return otherwise;
    try {
      return work();
    } catch (error) {
      broken = error instanceof RangeError ? STACK_FULL : String(error);
      write(true, `error: ${broken}\n`);
      return otherwise;
    }
  };
  const finish = () => {
    const status = call(() => wasm.flux_status(), 1);
    done?.(status, broken ?? (wasm.flux_error() ? text() : null));
  };

  const pass = (data) => {
    // The address first: asking for room may move the memory.
    const room = wasm.flux_room(data.length);
    bytes(room, data.length).set(data);
  };
  pass(program);
  if (!call(() => wasm.flux_load())) {
    const error = broken ?? text();
    if (!broken) write(true, `error: ${error}\n`);
    done?.(1, error);
    return null;
  }

  // Browsers count a delay in 32 bits; a longer one is waited for in parts.
  const LONGEST = 2 ** 31 - 1;
  let timer;
  const run = (work) => {
    call(work);
    if (call(() => wasm.flux_changes(), 0)) show?.(JSON.parse(text()));
    clearTimeout(timer);
    const ms = call(() => wasm.flux_next_timer_in(), -1);
    if (ms < 0) {
      finish();
    } else {
      timer = setTimeout(() => run(() => wasm.flux_run_timers()), Math.min(Math.ceil(ms), LONGEST));
    }
  };
  run(() => wasm.flux_start());
  return {
    /// The element with this number was pressed.
    click(id) {
      run(() => wasm.flux_click(id));
    },
    /// The text of the field with this number is now `text`.
    input(id, text) {
      run(() => (pass(encoder.encode(text)), wasm.flux_input(id)));
    },
    /// The module's values, one `name = value` a line.
    bindings() {
      return call(() => (wasm.flux_bindings(), text()), "");
    },
  };
}

const isField = (element) => ["INPUT", "TEXTAREA", "SELECT"].includes(element.tagName);
const isBox = (element) => element.type === "checkbox" || element.type === "radio";

/// Shows `text` in a field. The cursor keeps its distance from the end, so
/// that it stays in place when the program changes what was typed before it.
function setText(field, text) {
  // Only the visitor can choose a file.
  if (field.value === text || field.type === "file") return;
  const { selectionEnd: at, value } = field;
  field.value = text;
  // A field without a cursor, such as a date, has `null` or nothing here.
  if (typeof at !== "number" || field.ownerDocument.activeElement !== field) return;
  const now = Math.max(0, field.value.length - (value.length - at));
  field.setSelectionRange(now, now);
}

/// The program's page inside `root`. `click(id)` is called when an element
/// that sends an event is pressed: the innermost one, if it is in another.
/// `input(id, text)` is called when the text of a field changes. Returns the
/// function that applies changes.
export function view(root, { click, input }) {
  const elements = new Map([[0, root]]);
  const numbers = new WeakMap();
  const clickable = new Set();
  const typable = new Set();
  // What the program says of its fields. A browser keeps what the visitor
  // typed or checked apart from the attributes.
  const texts = new Map();
  const checked = new Set();
  const settle = (id) => {
    const field = elements.get(id);
    if (!field || !isField(field)) return;
    if (texts.has(id)) setText(field, texts.get(id));
    if (isBox(field)) field.checked = checked.has(id);
  };
  // All of them each time: the program may not have taken what the visitor
  // did, checking one of several choices unchecks another, and new options
  // change what a list shows. `ids` are fields the program may say nothing of.
  const settleAll = (ids) => new Set([...ids, ...texts.keys(), ...checked]).forEach(settle);
  const sender = (event, actions) => {
    for (let at = event.target; at && at !== root; at = at.parentElement) {
      if (at.disabled) return undefined;
      if (actions.has(numbers.get(at))) return numbers.get(at);
    }
    return undefined;
  };
  root.addEventListener("click", (event) => {
    const id = sender(event, clickable);
    if (id === undefined) return;
    click(id);
    settleAll([id]);
  });
  root.addEventListener("input", (event) => {
    const id = sender(event, typable);
    if (id === undefined) return;
    input(id, event.target.value);
    settleAll([id]);
  });
  // Without an address to send it to, sending a form would load the page
  // again. Its button of type `submit` is pressed first, by Enter too.
  root.addEventListener("submit", (event) => {
    if (!event.target.hasAttribute("action")) event.preventDefault();
  });
  const forget = (element) => {
    const id = numbers.get(element);
    [elements, clickable, typable, texts, checked].forEach((of) => of.delete(id));
    for (const child of element.children) forget(child);
  };
  // Fields that changed. They are set after the rest, as what a field accepts
  // depends on its type, its limits, and its options.
  let fields = [];
  const property = (id, name, value) => {
    if (!isField(elements.get(id)) || !["value", "checked"].includes(name)) return false;
    if (name === "value") texts.set(id, value ?? "");
    else if (value === null) checked.delete(id);
    else checked.add(id);
    fields.push(id);
    return true;
  };
  const apply = {
    new(id, tag) {
      const element = root.ownerDocument.createElement(tag);
      elements.set(id, element);
      numbers.set(element, id);
    },
    text: (id, text) => (elements.get(id).textContent = text),
    set: (id, name, value) => property(id, name, value) || elements.get(id).setAttribute(name, value),
    unset: (id, name) => property(id, name, null) || elements.get(id).removeAttribute(name),
    put: (id, parent, before) =>
      elements.get(parent).insertBefore(elements.get(id), before ? elements.get(before) : null),
    remove(id) {
      const element = elements.get(id);
      element.remove();
      forget(element);
    },
    click: (id, on) => (on ? clickable.add(id) : clickable.delete(id)),
    input: (id, on) => (on ? typable.add(id) : typable.delete(id)),
  };
  return (changes) => {
    const focused = root.ownerDocument.activeElement;
    for (const [what, ...rest] of changes) apply[what](...rest);
    settleAll(fields);
    fields = [];
    // Moving an element takes the focus from it.
    if (focused?.isConnected && focused !== root.ownerDocument.activeElement) {
      focused.focus({ preventScroll: true });
    }
  };
}

/// Text arrives in pieces, and a browser's console writes whole lines. What
/// is left without an end of line waits for one, or for `flush`.
export function lines(log) {
  let rest = "";
  const add = (text) => {
    const parts = (rest + text).split("\n");
    rest = parts.pop();
    parts.forEach((line) => log(line));
  };
  add.flush = () => {
    if (rest) add("\n");
  };
  return add;
}

/// Shows why the page stopped, above everything on it.
function showError(message) {
  const bar = document.createElement("pre");
  bar.setAttribute("role", "alert");
  bar.style.cssText =
    "position:fixed;inset:0 0 auto 0;margin:0;padding:12px 16px;z-index:2147483647;" +
    "max-height:50vh;overflow:auto;white-space:pre-wrap;font:14px/1.4 monospace;" +
    "color:#fff;background:#b00020";
  bar.textContent = `error: ${message}`;
  document.body.append(bar);
}

async function file(name) {
  const response = await fetch(new URL(name, import.meta.url));
  if (!response.ok) throw new Error(`${name}: ${response.status} ${response.statusText}`);
  return response.arrayBuffer();
}

/// How `row` and `column` look, below any style the page has of its own.
const STYLE = `@layer flux {
  .column, .row { display: flex; gap: 0.5em; }
  .column { flex-direction: column; align-items: flex-start; }
  .row { flex-wrap: wrap; align-items: center; }
}`;

/// Where the program's page goes: the element with the id `page`, or the
/// end of the document.
function pageRoot() {
  const own = document.getElementById("page");
  return own ?? document.body.appendChild(document.createElement("div"));
}

async function startPage() {
  const [out, err] = [lines(console.log), lines(console.error)];
  try {
    const [wasm, program] = await Promise.all([file("flux_web.wasm"), file("app.flxc")]);
    const module = await WebAssembly.compile(wasm);
    const style = new CSSStyleSheet();
    style.replaceSync(STYLE);
    document.adoptedStyleSheets.push(style);
    let failed = false;
    const page = await start(module, new Uint8Array(program), {
      write: (toErr, text) => (toErr ? err : out)(text),
      show: view(pageRoot(), {
        click: (id) => page.click(id),
        input: (id, text) => page.input(id, text),
      }),
      done: (_status, error) => {
        out.flush();
        err.flush();
        if (error && !failed) showError(error);
        failed ||= error !== null;
      },
    });
  } catch (error) {
    console.error(error);
    showError(`the page could not start: ${error.message}`);
  }
}

if (globalThis.document) startPage();
