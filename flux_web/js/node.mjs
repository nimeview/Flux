// Runs a compiled program as `flux run --quiet` would, for the tests:
//   node node.mjs flux_web.wasm app.flxc [--bindings]
import fs from "node:fs";
import { start } from "./flux.js";

const [wasm, program, bindings] = process.argv.slice(2);
const write = (toErr, text) => fs.writeSync(toErr ? 2 : 1, text);
let status;
const done = (s) => {
  status = s;
  // `start` has not returned yet when the program sets no timer.
  setTimeout(() => {
    if (bindings && status === 0) write(false, page.bindings());
    process.exitCode = status;
  });
};
const module = await WebAssembly.compile(fs.readFileSync(wasm));
const page = await start(module, fs.readFileSync(program), { write, done });
