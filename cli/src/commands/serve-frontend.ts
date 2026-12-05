import { Command } from "commander";
import express from "express";
import EventEmitter from "node:events";
import os from "node:os";
import path from "node:path";
import { buildFrontendFiles, currentImportsGlobalVue, parseArgs } from "./build-frontend";
import chokidar from "chokidar";

export const serveFrontendCommand = new Command("serve-frontend")
    .description("Compile all pages into a dist directory")
    .action(async (opts: null, cmd: Command) => {
        const app = express();

        app.use((req, res, next) => {
            res.header(`Access-Control-Allow-Origin`, `*`);
            res.header(`Access-Control-Allow-Methods`, `GET, OPTIONS`);
            res.header(
                `Access-Control-Allow-Headers`,
                `Content-Type, Authorization, X-App, X-Version, X-Request-ID`,
            );
            if (req.method === "OPTIONS") {
                res.status(204).end();
                return;
            }
            next();
        });

        app.get("/dev/css", async (req, res) => {
            res.end(lastCSS);
        });
        app.get("/dev/js", async (req, res) => {
            res.json({
                code: lastJS,
                currentImportsGlobalVue: [...currentImportsGlobalVue].map((e) =>
                    e.trim(),
                ),
            });
        });

        const pagesDir = path.resolve(process.cwd(), parseArgs().plugin);
        const watchUpdates = chokidar.watch(pagesDir);

        app.get("/streaming", (req, res) => {
            res.setHeader("Cache-Control", "no-cache");
            res.setHeader("Content-Type", "text/event-stream");
            res.setHeader("Access-Control-Allow-Origin", "*");
            res.setHeader("Connection", "keep-alive");
            res.flushHeaders(); // flush the headers to establish SSE with client

            updateEvents.on("jsUpdate", () => {
                res.write(`id:0\nevent:reloadJS\ndata:js\n\n`);
            });
            updateEvents.on("cssUpdate", () => {
                res.write(`id:0\nevent:reloadCSS\ndata:css\n\n`);
            });
            updateEvents.on("buildError", (msg) => {
                res.write(
                    "id:0\nevent:buildError\ndata:" +
                        JSON.stringify(String(msg)) +
                        "\n\n",
                );
            });
            updateEvents.on("buildOk", () => {
                res.write("id:0\nevent:buildOk\ndata:ok\n\n");
            });
            // If client closes connection, stop sending events
            res.on("close", () => {
                // watcher.
                res.end();
            });
        });

        scheduleBuild().then(() => {
            const server = app.listen(3003, () => {
                const addr = server.address();
                const bind = typeof addr === "object" && addr ? `${addr.address}:${addr.port}` : "?:3003";
                console.log(`Dev server is running`);
                console.log(`  listen on:   ${bind}`);
                console.log(`  connect via: http://localhost:3003`);
                for (const name of Object.keys(os.networkInterfaces())) {
                    for (const ni of os.networkInterfaces()[name] ?? []) {
                        if (ni && !ni.internal && ni.family === "IPv4") {
                            console.log(`  connect via: http://${ni.address}:3003`);
                        }
                    }
                }

                watchUpdates.on("all", (event, filePath) => {
                    let beforeTSJS = tsJS;
                    let beforeTSCSS = tsCSS;

                    scheduleBuild().then(() => {
                        if (beforeTSCSS != tsCSS) {
                            updateEvents.emit("cssUpdate");
                        }
                        if (beforeTSJS != tsJS) {
                            updateEvents.emit("jsUpdate");
                        }
                    });
                });
            });
        });
    });

let lastCSS = "",
    lastJS = "",
    tsJS = new Date().getTime(),
    tsCSS = new Date().getTime();

const updateEvents = new EventEmitter();
let buildFailed = false;

// Serialize rebuilds: chokidar can fire several events per save, and overlapping
// builds race on lastJS/lastCSS (last writer wins).
let buildQueue: Promise<void> = Promise.resolve();
function scheduleBuild(): Promise<void> {
    buildQueue = buildQueue.then(() => buildInMemory()).catch(() => {});
    return buildQueue;
}

export async function buildInMemory() {
    console.log("Building...");
    let result;
    try {
        result = await buildFrontendFiles(false);
    } catch (e: any) {
        // keep serving the last good bundle, but tell connected clients
        const msg = e?.message || String(e);
        console.error("Build failed:", msg);
        buildFailed = true;
        updateEvents.emit("buildError", msg);
        return;
    }
    if (buildFailed) {
        // previous build failed and the bundle didn't change since (last good
        // was kept), so no reloadJS/reloadCSS fires — tell clients explicitly
        buildFailed = false;
        updateEvents.emit("buildOk");
    }

    const js = result
        .outputFiles!.filter((e) => e.path.endsWith(".js"))
        .map((e) => e.text)
        .join("\n");
    const css = result
        .outputFiles!.filter((e) => e.path.endsWith(".css"))
        .map((e) => e.text)
        .join("\n");

    if (js != lastJS) {
        tsJS = new Date().getTime();
        lastJS = js;
    }
    if (css != lastCSS) {
        tsCSS = new Date().getTime();
        lastCSS = css;
    }
    console.log("Build done!");
}
