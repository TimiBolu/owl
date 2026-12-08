var __awaiter = (this && this.__awaiter) || function (thisArg, _arguments, P, generator) {
    function adopt(value) { return value instanceof P ? value : new P(function (resolve) { resolve(value); }); }
    return new (P || (P = Promise))(function (resolve, reject) {
        function fulfilled(value) { try { step(generator.next(value)); } catch (e) { reject(e); } }
        function rejected(value) { try { step(generator["throw"](value)); } catch (e) { reject(e); } }
        function step(result) { result.done ? resolve(result.value) : adopt(result.value).then(fulfilled, rejected); }
        step((generator = generator.apply(thisArg, _arguments || [])).next());
    });
};
var __generator = (this && this.__generator) || function (thisArg, body) {
    var _ = { label: 0, sent: function() { if (t[0] & 1) throw t[1]; return t[1]; }, trys: [], ops: [] }, f, y, t, g = Object.create((typeof Iterator === "function" ? Iterator : Object).prototype);
    return g.next = verb(0), g["throw"] = verb(1), g["return"] = verb(2), typeof Symbol === "function" && (g[Symbol.iterator] = function() { return this; }), g;
    function verb(n) { return function (v) { return step([n, v]); }; }
    function step(op) {
        if (f) throw new TypeError("Generator is already executing.");
        while (g && (g = 0, op[0] && (_ = 0)), _) try {
            if (f = 1, y && (t = op[0] & 2 ? y["return"] : op[0] ? y["throw"] || ((t = y["return"]) && t.call(y), 0) : y.next) && !(t = t.call(y, op[1])).done) return t;
            if (y = 0, t) op = [op[0] & 2, t.value];
            switch (op[0]) {
                case 0: case 1: t = op; break;
                case 4: _.label++; return { value: op[1], done: false };
                case 5: _.label++; y = op[1]; op = [0]; continue;
                case 7: op = _.ops.pop(); _.trys.pop(); continue;
                default:
                    if (!(t = _.trys, t = t.length > 0 && t[t.length - 1]) && (op[0] === 6 || op[0] === 2)) { _ = 0; continue; }
                    if (op[0] === 3 && (!t || (op[1] > t[0] && op[1] < t[3]))) { _.label = op[1]; break; }
                    if (op[0] === 6 && _.label < t[1]) { _.label = t[1]; t = op; break; }
                    if (t && _.label < t[2]) { _.label = t[2]; _.ops.push(op); break; }
                    if (t[2]) _.ops.pop();
                    _.trys.pop(); continue;
            }
            op = body.call(thisArg, _);
        } catch (e) { op = [6, e]; y = 0; } finally { f = t = 0; }
        if (op[0] & 5) throw op[1]; return { value: op[0] ? op[1] : void 0, done: true };
    }
};
var __asyncValues = (this && this.__asyncValues) || function (o) {
    if (!Symbol.asyncIterator) throw new TypeError("Symbol.asyncIterator is not defined.");
    var m = o[Symbol.asyncIterator], i;
    return m ? m.call(o) : (o = typeof __values === "function" ? __values(o) : o[Symbol.iterator](), i = {}, verb("next"), verb("throw"), verb("return"), i[Symbol.asyncIterator] = function () { return this; }, i);
    function verb(n) { i[n] = o[n] && function (v) { return new Promise(function (resolve, reject) { v = o[n](v), settle(resolve, reject, v.done, v.value); }); }; }
    function settle(resolve, reject, d, v) { Promise.resolve(v).then(function(v) { resolve({ value: v, done: d }); }, reject); }
};
import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";
import path from "node:path";
/**
 * Proxies /_owl_proxy/<path> to the owl-server URL specified in the
 * X-Owl-Target header, eliminating CORS restrictions for any local or remote
 * owl-server instance.
 */
function owlProxyPlugin() {
    var _this = this;
    var middleware = function (req, res, next) { return __awaiter(_this, void 0, void 0, function () {
        var rawTarget, targetBase, upstreamPath, upstreamUrl, chunks, chunk, e_1_1, body, headers, upstream, text, err_1;
        var _a, req_1, req_1_1;
        var _b, e_1, _c, _d;
        return __generator(this, function (_e) {
            switch (_e.label) {
                case 0:
                    if (!req.url || !req.url.startsWith("/_owl_proxy/")) {
                        next();
                        return [2 /*return*/];
                    }
                    rawTarget = req.headers["x-owl-target"];
                    targetBase = (Array.isArray(rawTarget) ? rawTarget[0] : rawTarget || "").trim().replace(/\/+$/, "");
                    if (!targetBase || (!targetBase.startsWith("http://") && !targetBase.startsWith("https://"))) {
                        res.statusCode = 400;
                        res.setHeader("Content-Type", "application/json");
                        res.end(JSON.stringify({ error: { code: "invalid_request", message: "Missing or invalid X-Owl-Target header" } }));
                        return [2 /*return*/];
                    }
                    upstreamPath = req.url.slice("/_owl_proxy".length);
                    upstreamUrl = "".concat(targetBase).concat(upstreamPath);
                    _e.label = 1;
                case 1:
                    _e.trys.push([1, 16, , 17]);
                    chunks = [];
                    _e.label = 2;
                case 2:
                    _e.trys.push([2, 7, 8, 13]);
                    _a = true, req_1 = __asyncValues(req);
                    _e.label = 3;
                case 3: return [4 /*yield*/, req_1.next()];
                case 4:
                    if (!(req_1_1 = _e.sent(), _b = req_1_1.done, !_b)) return [3 /*break*/, 6];
                    _d = req_1_1.value;
                    _a = false;
                    chunk = _d;
                    chunks.push(typeof chunk === "string" ? Buffer.from(chunk) : chunk);
                    _e.label = 5;
                case 5:
                    _a = true;
                    return [3 /*break*/, 3];
                case 6: return [3 /*break*/, 13];
                case 7:
                    e_1_1 = _e.sent();
                    e_1 = { error: e_1_1 };
                    return [3 /*break*/, 13];
                case 8:
                    _e.trys.push([8, , 11, 12]);
                    if (!(!_a && !_b && (_c = req_1.return))) return [3 /*break*/, 10];
                    return [4 /*yield*/, _c.call(req_1)];
                case 9:
                    _e.sent();
                    _e.label = 10;
                case 10: return [3 /*break*/, 12];
                case 11:
                    if (e_1) throw e_1.error;
                    return [7 /*endfinally*/];
                case 12: return [7 /*endfinally*/];
                case 13:
                    body = chunks.length > 0 ? Buffer.concat(chunks) : undefined;
                    headers = {};
                    if (req.headers["content-type"])
                        headers["Content-Type"] = String(req.headers["content-type"]);
                    if (req.headers["authorization"])
                        headers["Authorization"] = String(req.headers["authorization"]);
                    if (req.headers["idempotency-key"])
                        headers["Idempotency-Key"] = String(req.headers["idempotency-key"]);
                    return [4 /*yield*/, fetch(upstreamUrl, {
                            method: req.method || "GET",
                            headers: headers,
                            body: req.method === "GET" || req.method === "HEAD" ? undefined : body,
                        })];
                case 14:
                    upstream = _e.sent();
                    return [4 /*yield*/, upstream.text()];
                case 15:
                    text = _e.sent();
                    res.statusCode = upstream.status;
                    res.setHeader("Content-Type", upstream.headers.get("content-type") || "application/json");
                    res.end(text);
                    return [3 /*break*/, 17];
                case 16:
                    err_1 = _e.sent();
                    res.statusCode = 502;
                    res.setHeader("Content-Type", "application/json");
                    res.end(JSON.stringify({
                        error: {
                            code: "unreachable",
                            message: "Cannot reach owl-server at ".concat(targetBase, ": ").concat(err_1 instanceof Error ? err_1.message : String(err_1)),
                        },
                    }));
                    return [3 /*break*/, 17];
                case 17: return [2 /*return*/];
            }
        });
    }); };
    return {
        name: "owl-proxy",
        configureServer: function (server) {
            server.middlewares.use(middleware);
        },
        configurePreviewServer: function (server) {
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
