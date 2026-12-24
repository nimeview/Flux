// Runs every program of the repository that a browser allows on
// `flux_web.wasm` in Node, and compares output and exit status with
// `flux run --vm`. Called by scripts/check-web.sh:
//   node compare.mjs FLUX PACK WASM FILE...
import { execFile, execFileSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const [flux, pack, wasm, ...files] = process.argv.slice(2);
const runner = fileURLToPath(new URL("node.mjs", import.meta.url));
const dir = fs.mkdtempSync(path.join(os.tmpdir(), "flux-web-"));
process.on("exit", () => fs.rmSync(dir, { recursive: true, force: true }));

const run = (command, args) =>
  new Promise((done) => {
    const options = { timeout: 60_000, maxBuffer: 1 << 28 };
    const child = execFile(command, args, options, (error, out, err) =>
      done({ status: error ? (error.code ?? "killed") : 0, out, err }),
    );
    child.stdin.end();
  });
// These print how long they took.
const timed = /^comparison\/(reactive\/flux|f3)\//;
const steady = (file, text) => (timed.test(file) ? text.replace(/\d+(\.\d+)?/g, "N") : text);
const errorLine = (text) => text.split("\n").find((line) => line.startsWith("error: "));

const programs = execFileSync(pack, [dir, ...files], { encoding: "utf8", maxBuffer: 1 << 28 })
  .trim()
  .split("\n")
  .map((line) => line.split("\t"));
const missing = files.filter((f) => f.startsWith("flux_web/programs/") && !programs.some((p) => p[2] === f));
if (missing.length) throw new Error(`written for the web, but refused there: ${missing.join(", ")}`);
let different = 0;
const compare = async ([n, hasMain, file]) => {
  const bindings = hasMain === "true" ? [] : ["--bindings"];
  const [here, there] = await Promise.all([
    run(flux, ["run", "--quiet", "--vm", "--no-cache", file]),
    run("node", [runner, wasm, path.join(dir, `${n}.flxc`), ...bindings]),
  ]);
  const problems = [];
  if (here.status !== there.status) problems.push(`status ${here.status}, on the web ${there.status}`);
  if (steady(file, here.out) !== steady(file, there.out)) problems.push("output");
  // A failure while the modules start is drawn with its source by `flux run`.
  const error = errorLine(here.err);
  if (error && error !== errorLine(there.err)) problems.push(`"${error}", on the web "${errorLine(there.err)}"`);
  if (problems.length) {
    different++;
    console.log(`DIFFERENT ${file}: ${problems.join("; ")}\n${there.err.slice(0, 400)}`);
  }
};
const queue = [...programs];
await Promise.all(
  Array.from({ length: 6 }, async () => {
    while (queue.length) await compare(queue.shift());
  }),
);
console.log(`${programs.length} of ${files.length} programs run on the web, ${different} differently`);
process.exitCode = different || !programs.length ? 1 : 0;
