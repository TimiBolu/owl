import http from "node:http";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const DIST_DIR = path.join(__dirname, "dist");
const PORT = Number(process.env.PORT || 4000);
const HOST = process.env.HOST || "127.0.0.1";

// The proxy below sends a request wherever its X-Owl-Target header says.
// On this machine that is the point of it. Reachable from elsewhere it
// would fetch any address for anyone, so that has to be asked for.
const LOCAL = ["127.0.0.1", "localhost", "::1"];
if (!LOCAL.includes(HOST) && process.env.OWL_EXPLORER_ALLOW_REMOTE !== "1") {
  console.error(
    `Owl Explorer will not listen on ${HOST}: its proxy would be open to anyone who can reach it. ` +
      "Set OWL_EXPLORER_ALLOW_REMOTE=1 to listen there anyway.",
  );
  process.exit(1);
}

const MIME = {
  ".html": "text/html; charset=utf-8",
  ".js": "application/javascript; charset=utf-8",
  ".css": "text/css; charset=utf-8",
  ".json": "application/json; charset=utf-8",
  ".svg": "image/svg+xml",
  ".png": "image/png",
  ".woff2": "font/woff2",
  ".ico": "image/x-icon",
};

async function handleProxy(req, res) {
  const rawTarget = req.headers["x-owl-target"];
  const targetBase = (Array.isArray(rawTarget) ? rawTarget[0] : rawTarget || "").trim().replace(/\/+$/, "");
  if (!targetBase || (!targetBase.startsWith("http://") && !targetBase.startsWith("https://"))) {
    res.writeHead(400, { "Content-Type": "application/json" });
    res.end(JSON.stringify({ error: { code: "invalid_request", message: "Missing or invalid X-Owl-Target header" } }));
    return;
  }

  const upstreamPath = req.url.slice("/_owl_proxy".length);
  const upstreamUrl = `${targetBase}${upstreamPath}`;

  try {
    const chunks = [];
    for await (const chunk of req) chunks.push(chunk);
    const body = chunks.length > 0 ? Buffer.concat(chunks) : undefined;

    const headers = {};
    if (req.headers["content-type"]) headers["Content-Type"] = String(req.headers["content-type"]);
    if (req.headers["authorization"]) headers["Authorization"] = String(req.headers["authorization"]);
    if (req.headers["idempotency-key"]) headers["Idempotency-Key"] = String(req.headers["idempotency-key"]);

    const upstream = await fetch(upstreamUrl, {
      method: req.method || "GET",
      headers,
      body: req.method === "GET" || req.method === "HEAD" ? undefined : body,
    });
    const text = await upstream.text();
    res.writeHead(upstream.status, {
      "Content-Type": upstream.headers.get("content-type") || "application/json",
    });
    res.end(text);
  } catch (err) {
    res.writeHead(502, { "Content-Type": "application/json" });
    res.end(
      JSON.stringify({
        error: {
          code: "unreachable",
          message: `Cannot reach owl-server at ${targetBase}: ${err instanceof Error ? err.message : String(err)}`,
        },
      }),
    );
  }
}

function serveStatic(req, res) {
  const urlPath = (req.url || "/").split("?")[0];
  let filePath = path.join(DIST_DIR, urlPath === "/" ? "index.html" : urlPath);
  if (!filePath.startsWith(DIST_DIR)) {
    res.writeHead(403);
    res.end("Forbidden");
    return;
  }
  if (!fs.existsSync(filePath) || fs.statSync(filePath).isDirectory()) {
    filePath = path.join(DIST_DIR, "index.html");
  }
  if (!fs.existsSync(filePath)) {
    res.writeHead(404);
    res.end("Build owl_explorer first: npm run build");
    return;
  }
  const ext = path.extname(filePath);
  res.writeHead(200, { "Content-Type": MIME[ext] || "application/octet-stream" });
  fs.createReadStream(filePath).pipe(res);
}

const server = http.createServer((req, res) => {
  if (req.url && req.url.startsWith("/_owl_proxy/")) {
    void handleProxy(req, res);
    return;
  }
  serveStatic(req, res);
});

server.listen(PORT, HOST, () => {
  console.log(`Owl Explorer running at http://${HOST}:${PORT}`);
});
