// Runs a compiled Flux program on `flux_web.wasm`. In a browser this file
// starts `app.flxc` from its own folder; `flux build --target web` writes it
// there.

const decoder = new TextDecoder();

// `flux run` makes its stack longer as needed; a browser's cannot grow.
const STACK_FULL =
  "runtime error: call depth limit exceeded (events and callbacks nested deeper than a browser allows)";

/// Starts `program` (bytes) on the compiled `module`. `write(toErr, text)`
/// receives what the program prints. `done(status, error)`, if given, is
/// called when no timer is left; `error` says why, if the program failed.
export async function start(module, program, write, done) {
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

  // The address first: asking for room may move the memory.
  const room = wasm.flux_room(program.length);
  bytes(room, program.length).set(program);
  if (!call(() => wasm.flux_load())) {
    const error = broken ?? text();
    if (!broken) write(true, `error: ${error}\n`);
    done?.(1, error);
    return null;
  }

  // Browsers count a delay in 32 bits; a longer one is waited for in parts.
  const LONGEST = 2 ** 31 - 1;
  const wait = () => {
    const ms = call(() => wasm.flux_next_timer_in(), -1);
    if (ms < 0) {
      finish();
    } else {
      setTimeout(() => {
        call(() => wasm.flux_run_timers());
        wait();
      }, Math.min(Math.ceil(ms), LONGEST));
    }
  };
  call(() => wasm.flux_start());
  wait();
  return {
    /// The module's values, one `name = value` a line.
    bindings() {
      return call(() => (wasm.flux_bindings(), text()), "");
    },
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

async function startPage() {
  const [out, err] = [lines(console.log), lines(console.error)];
  try {
    const [wasm, program] = await Promise.all([file("flux_web.wasm"), file("app.flxc")]);
    const module = await WebAssembly.compile(wasm);
    await start(
      module,
      new Uint8Array(program),
      (toErr, text) => (toErr ? err : out)(text),
      (_status, error) => {
        out.flush();
        err.flush();
        if (error) showError(error);
      },
    );
  } catch (error) {
    console.error(error);
    showError(`the page could not start: ${error.message}`);
  }
}

if (globalThis.document) startPage();
