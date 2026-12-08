import { defineConfig, type Plugin } from "vite";
import react from "@vitejs/plugin-react";
import path from "node:path";
import type { IncomingMessage, ServerResponse } from "node:http";

/**
 * Proxies /_owl_proxy/<path> to the owl-server URL specified in the
 * X-Owl-Target header, eliminating CORS restrictions for any local or remote
 * owl-server instance.
 */
function owlProxyPlugin(): Plugin {
  const middleware = async (req: IncomingMessage, res: ServerResponse, next: () => void) => {
    if (!req.url || !req.url.startsWith("/_owl_proxy/")) {
      next();
      return;
    }

    const rawTarget = req.headers["x-owl-target"];
    const targetBase = (Array.isArray(rawTarget) ? rawTarget[0] : rawTarget || "").trim().replace(/\/+$/, "");
    if (!targetBase || (!targetBase.startsWith("http://") && !targetBase.startsWith("https://"))) {
      res.statusCode = 400;
      res.setHeader("Content-Type", "application/json");
      res.end(JSON.stringify({ error: { code: "invalid_request", message: "Missing or invalid X-Owl-Target header" } }));
      return;
    }

    const upstreamPath = req.url.slice("/_owl_proxy".length);
    const upstreamUrl = `${targetBase}${upstreamPath}`;

    try {
      const chunks: Buffer[] = [];
      for await (const chunk of req) {
        chunks.push(typeof chunk === "string" ? Buffer.from(chunk) : chunk);
      }
      const body = chunks.length > 0 ? Buffer.concat(chunks) : undefined;

      const headers: Record<string, string> = {};
      if (req.headers["content-type"]) headers["Content-Type"] = String(req.headers["content-type"]);
      if (req.headers["authorization"]) headers["Authorization"] = String(req.headers["authorization"]);
      if (req.headers["idempotency-key"]) headers["Idempotency-Key"] = String(req.headers["idempotency-key"]);

      const upstream = await fetch(upstreamUrl, {
        method: req.method || "GET",
        headers,
        body: req.method === "GET" || req.method === "HEAD" ? undefined : body,
      });

      const text = await upstream.text();
      res.statusCode = upstream.status;
      res.setHeader("Content-Type", upstream.headers.get("content-type") || "application/json");
      res.end(text);
    } catch (err) {
      res.statusCode = 502;
      res.setHeader("Content-Type", "application/json");
      res.end(
        JSON.stringify({
          error: {
            code: "unreachable",
            message: `Cannot reach owl-server at ${targetBase}: ${err instanceof Error ? err.message : String(err)}`,
          },
        }),
      );
    }
  };

  return {
    name: "owl-proxy",
    configureServer(server) {
      server.middlewares.use(middleware);
    },
    configurePreviewServer(server) {
      server.middlewares.use(middleware);
    },
  };
}

export default defineConfig({
  plugins: [react(), owlProxyPlugin()],
  resolve: {
    alias: {
      "@": path.resolve(__dirname, "./src"),
    },
  },
  build: {
    outDir: "dist",
    emptyOutDir: true,
  },
});
