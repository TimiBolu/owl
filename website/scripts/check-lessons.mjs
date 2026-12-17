// Runs every lesson on the real engine: each step's starter must run, its solution must meet its
// goal, and its starter must not already meet it (or there would be nothing to do).
//
//   npm run lessons
import { readFileSync } from "node:fs";
import ts from "typescript";
import init, { Owl } from "../public/owl/owl_wasm.js";

// The lessons are TypeScript, and this Node may not read it: turn them into JavaScript first.
const source = readFileSync(new URL("../src/lib/lessons.ts", import.meta.url), "utf8");
const js = ts.transpileModule(source, { compilerOptions: { module: ts.ModuleKind.ESNext, target: ts.ScriptTarget.ES2022 } });
const { LESSONS, missed } = await import(`data:text/javascript;base64,${Buffer.from(js.outputText).toString("base64")}`);

await init({ module_or_path: readFileSync(new URL("../public/owl/owl_wasm_bg.wasm", import.meta.url)) });

let bad = 0;
const fail = (where, what) => {
  bad++;
  console.log(`  ✗ ${where}: ${what}`);
};

for (const lesson of LESSONS) {
  console.log(lesson.slug);
  lesson.steps.forEach((step, i) => {
    const where = `step ${i + 1} (${step.title})`;
    const fresh = () => {
      const owl = new Owl();
      const loaded = JSON.parse(owl.run(lesson.setup + "\n" + (step.setup ?? "")));
      if (loaded.errors.length) fail(where, `setup: ${loaded.errors[0]}`);
      return owl;
    };
    const run = (code) => JSON.parse(fresh().run(code));

    const starter = run(step.code);
    if (starter.errors.length) fail(where, `the starter does not run: ${starter.errors[0]}`);

    const solved = run(step.solution);
    if (solved.errors.length) fail(where, `the solution does not run: ${solved.errors[0]}`);
    else if (step.goal) {
      const why = missed(step.goal, solved);
      if (why) fail(where, `the solution misses its goal: ${why}  (gave ${JSON.stringify(solved.rows)})`);
      if (!starter.errors.length && !missed(step.goal, starter)) fail(where, "the starter already meets the goal");
    }
  });
}

console.log(bad ? `\n${bad} problem${bad === 1 ? "" : "s"}` : "\nevery lesson holds");
process.exit(bad ? 1 : 0);
