// Runs a compiled Flux program on `flux_web.wasm`.

const decoder = new TextDecoder();

// `flux run` makes its stack longer as needed; a browser's cannot grow.
const STACK_FULL =
  "call depth limit exceeded (events and callbacks nested deeper than a browser allows)";

/// Starts `program` (bytes) on the compiled `module`. `write(toErr, text)`
/// receives what the program prints. `done(status)`, if given, is called when
/// no timer is left; a page goes on from there with its events.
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
  let broken = false;
  const call = (work, otherwise) => {
    if (broken) return otherwise;
    try {
      return work();
    } catch (error) {
      broken = true;
      const full = error instanceof RangeError;
      write(true, full ? `error: runtime error: ${STACK_FULL}\n` : `error: ${error}\n`);
      return otherwise;
    }
  };
  const status = () => call(() => wasm.flux_status(), 1);

  // The address first: asking for room may move the memory.
  const room = wasm.flux_room(program.length);
  bytes(room, program.length).set(program);
  if (!call(() => wasm.flux_load())) {
    if (!broken) write(true, `error: ${text()}\n`);
    done?.(1);
    return null;
  }

  // Browsers count a delay in 32 bits; a longer one is waited for in parts.
  const LONGEST = 2 ** 31 - 1;
  const wait = () => {
    const ms = call(() => wasm.flux_next_timer_in(), -1);
    if (ms < 0) {
      done?.(status());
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

/// Text arrives in pieces, and a browser's console writes whole lines.
export function lines(log) {
  let rest = "";
  return (text) => {
    const parts = (rest + text).split("\n");
    rest = parts.pop();
    parts.forEach((line) => log(line));
  };
}
