import { describe, it, expect, afterAll } from "vitest";
import path from "node:path";
import fs from "node:fs";
import os from "node:os";
import { buildFrontendFiles } from "./build-frontend";

function makePlugin(dir: string, css: string, main: string): string {
    const pagesDir = path.join(dir, "pages");
    fs.mkdirSync(pagesDir, { recursive: true });
    fs.writeFileSync(path.join(pagesDir, "theme.css"), css);
    fs.writeFileSync(path.join(pagesDir, "main.ts"), main);
    return pagesDir;
}

const THEME_CSS = `
@import "tailwindcss/theme.css" layer(theme);
@import "tailwindcss/utilities.css" layer(utilities);

@theme {
    --color-surface-card: var(--p-surface-card, #ffffff);
}
`;

describe("build-frontend tailwind pipeline", () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "alcedo-test-bf-"));

    afterAll(() => {
        fs.rmSync(root, { recursive: true, force: true });
    });

    it("compiles theme+utilities subpath imports into native @layer output without preflight", async () => {
        const dir = path.join(root, "tw");
        const pagesDir = makePlugin(
            dir,
            THEME_CSS,
            'import "./theme.css";\nconst el = `<div class="flex bg-surface-card"></div>`;\nexport default el;\n',
        );
        const outDir = path.join(dir, "dist");
        await buildFrontendFiles(outDir, pagesDir);
        const css = fs.readFileSync(path.join(outDir, "main.css"), "utf8");
        // utilities generated from classes found in the plugin dir
        expect(css).toContain(".flex");
        expect(css).toContain(".bg-surface-card");
        // @theme variables emitted
        expect(css).toContain("--color-surface-card");
        // native cascade layers preserved (no preset-env :not(#\#) polyfill)
        expect(css).toContain("@layer");
        expect(css).not.toContain(":not(#");
        // no preflight reset
        expect(css).not.toContain("box-sizing");
    }, 60000);

    it("leaves plain css untouched when no tailwind import is present", async () => {
        const dir = path.join(root, "plain");
        const pagesDir = makePlugin(
            dir,
            ".foo { color: red; }\n",
            'import "./theme.css";\nexport default 1;\n',
        );
        const outDir = path.join(dir, "dist");
        await buildFrontendFiles(outDir, pagesDir);
        const css = fs.readFileSync(path.join(outDir, "main.css"), "utf8");
        expect(css).toContain(".foo");
        expect(css).not.toContain("@layer");
        expect(css).not.toContain("@theme");
    }, 60000);

    it('rewrites a bare `@import "tailwindcss"` to theme+utilities (preflight must never ship)', async () => {
        const dir = path.join(root, "bare");
        const pagesDir = makePlugin(
            dir,
            '@import "tailwindcss";\n',
            'import "./theme.css";\nconst el = `<div class="flex"></div>`;\nexport default el;\n',
        );
        const outDir = path.join(dir, "dist");
        await buildFrontendFiles(outDir, pagesDir);
        const css = fs.readFileSync(path.join(outDir, "main.css"), "utf8");
        expect(css).toContain(".flex");
        expect(css).toContain("@layer utilities");
        // bare import would pull in preflight — it must not be in the output
        expect(css).not.toContain("box-sizing");
        expect(css).not.toContain(":not(#");
    }, 60000);
});
