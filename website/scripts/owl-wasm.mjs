// Builds the engine for the browser and puts it where the site serves it:
//   npm run wasm
// Needs a Rust toolchain with the wasm32-unknown-unknown target, and wasm-pack.
// The files it writes into public/owl are committed, because the site is built
// in a container with no Rust in it. Run this again when the engine changes.
import { execFileSync } from "node:child_process";
import { cpSync, mkdirSync, readdirSync, rmSync, statSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const site = join(dirname(fileURLToPath(import.meta.url)), "..");
const crate = join(site, "..", "apps", "owl-wasm");
const built = join(crate, "pkg-site");
const served = join(site, "public", "owl");

// The `browser` profile, in the workspace's Cargo.toml, is a release build made small.
execFileSync("wasm-pack", ["build", crate, "--target", "web", "--profile", "browser", "--out-dir", built], { stdio: "inherit" });

// Only what the page loads: the module, the engine, and the few lines of
// JavaScript the engine calls for the browser's files. The two workers are ours, not built.
const ours = ["worker.js", "lesson-worker.js"];
for (const name of readdirSync(served)) if (!ours.includes(name)) rmSync(join(served, name), { recursive: true });
mkdirSync(served, { recursive: true });
cpSync(join(built, "owl_wasm.js"), join(served, "owl_wasm.js"));
cpSync(join(built, "owl_wasm_bg.wasm"), join(served, "owl_wasm_bg.wasm"));
cpSync(join(built, "snippets"), join(served, "snippets"), { recursive: true });

const head = execFileSync("git", ["-C", crate, "rev-parse", "--short", "HEAD"]).toString().trim();
// Changes to the engine or its wrapper that no commit holds yet are part of what was built.
const changed = execFileSync("git", ["-C", crate, "status", "--porcelain", "--", join(crate, "src"), join(crate, "..", "..", "src")]).toString().trim();
const commit = changed ? `${head} and uncommitted changes` : head;
const bytes = statSync(join(served, "owl_wasm_bg.wasm")).size;
writeFileSync(join(served, "build.json"), JSON.stringify({ builtFrom: commit, bytes }, null, 2) + "\n");
console.log(`\npublic/owl: engine built from ${commit}, ${(bytes / 1048576).toFixed(1)} MB`);
