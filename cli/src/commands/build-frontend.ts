import esbuild from "esbuild";
// @ts-ignore - unplugin-vue exports ./esbuild but types are not fully resolved
import Vue from "unplugin-vue/esbuild";
import postcss from "postcss";
// @ts-ignore - @tailwindcss/postcss only ships .d.mts types, unresolved under this moduleResolution
import tailwindcssImport from "@tailwindcss/postcss";
// CJS require of the ESM package yields a namespace; unwrap the real factory
const tailwindcss: any =
    (tailwindcssImport as any).default ?? tailwindcssImport;
import fs from "node:fs";
import path from "path";
import { Command } from "commander";

// Tailwind v4 resolves the `tailwindcss` package relative to the stylesheet,
// which fails for plugin projects that don't have it installed. Rewrite
// `@import "tailwindcss..."` to the CLI's own copy before the tailwind plugin runs.
// A bare `@import "tailwindcss"` would also pull in preflight, which must never
// land in the admin document (plugin CSS is injected into it) — expand it to
// theme + utilities only.
const tailwindPathPlugin = () => ({
    postcssPlugin: "alcedo-tailwind-path",
    Once(root: any) {
        root.walkAtRules("import", (rule: any) => {
            if (/^["']tailwindcss["']$/.test(rule.params.trim())) {
                console.warn(
                    '[page-compiler] `@import "tailwindcss"` includes preflight; rewriting to theme + utilities only (preflight would reset the admin shell)',
                );
                rule.replaceWith(
                    postcss.atRule({
                        name: "import",
                        params: `${JSON.stringify(require.resolve("tailwindcss/theme.css"))} layer(theme)`,
                    }),
                    postcss.atRule({
                        name: "import",
                        params: `${JSON.stringify(require.resolve("tailwindcss/utilities.css"))} layer(utilities)`,
                    }),
                );
                return;
            }
            rule.params = rule.params.replace(
                /["']tailwindcss(\/[^"']*)?["']/g,
                (_m: string, sub: string) =>
                    JSON.stringify(
                        require.resolve(`tailwindcss${sub || "/index.css"}`),
                    ),
            );
        });
    },
});

// Run Tailwind through postcss directly instead of @chialab/esbuild-plugin-postcss:
// that plugin appends postcss-preset-env whenever no local postcss config exists,
// and preset-env's cascade-layers polyfill rewrites `@layer` into `:not(#\#)`
// specificity hacks. The shipped plugin CSS would then be unlayered and would beat
// the admin shell's layered styles document-wide. Running postcss ourselves keeps
// native `@layer` intact.
const tailwindCssPlugin = (baseDir: string): esbuild.Plugin => ({
    name: "alcedo-tailwind-css",
    setup(build) {
        build.onLoad({ filter: /\.css$/ }, async (args) => {
            const source = await fs.promises.readFile(args.path, "utf8");
            const result = await postcss([
                tailwindPathPlugin(),
                // base: scan the plugin dir (not process.cwd()) for class candidates
                tailwindcss({ base: baseDir }),
            ]).process(source, { from: args.path });
            return { contents: result.css, loader: "css" };
        });
    },
});

export const buildFrontendCommand = new Command("build-frontend")
    .description("Compile the frontend code into a dist directory")
    .action(async (opts: null, cmd: Command) => {
        buildProdFiles().catch((err) => {
            console.error(`[page-compiler] Failed:`, err);
            process.exit(1);
        });
    });

// Resolve helper modules from the CLI's own node_modules — assuming the
// monorepo layout (dirname(cwd)/../node_modules) breaks when the CLI is invoked
// from a plugin dir whose parent has no vue installed.
const compilerNodeModules = path.resolve(__dirname, "..", "..", "node_modules");

interface CliArgs {
    plugin: string;
    output: string;
}

export function parseArgs(): CliArgs {
    let plugin = "./pages";
    let output = "./pages/dist";

    for (let i = 0; i < process.argv.length; i++) {
        const arg = process.argv[i];
        if (arg === "--plugin" && i + 1 < process.argv.length) {
            plugin = process.argv[i + 1];
        } else if (arg.startsWith("--plugin=")) {
            plugin = arg.split("=")[1];
        }
        if (arg === "--output" && i + 1 < process.argv.length) {
            output = process.argv[i + 1];
        } else if (arg.startsWith("--output=")) {
            output = arg.split("=")[1];
        }
    }

    return { plugin, output };
}

export let currentImportsGlobalVue = new Set<string>();
let importingModules =
    "createTextVNode,defineComponent,toDisplayString,createElementVNode,openBlock,createElementBlock,Fragment,renderSlot,createCommentVNode,useModel,vModelText,vModelSelect,withDirectives,withKeys,normalizeClass,renderList,computed,ref,onMounted,normalizeStyle,createComment,resolveComponent,resolveDirective,withCtx,toHandlers,mergeProps,createSlots,withScopeId,createStaticVNode,createBlock,popScopeId,pushScopeId,isRef,unref,isReactive,toRef,toRefs,isProxy,isReadonly,shallowRef,triggerRef,customRef,markRaw,toRaw,reactive,readonly,watch,watchEffect,watchPostEffect,watchSyncEffect,provide,inject,getCurrentInstance,h,nextTick,onBeforeMount,onBeforeUpdate,onBeforeUnmount,onUpdated,onUnmounted,onActivated,onDeactivated,onErrorCaptured,onRenderTracked,onRenderTriggered,isVNode,cloneVNode,createVNode,Transition,TransitionGroup,Teleport,Suspense,KeepAlive,defineAsyncComponent,defineEmits,defineExpose,defineProps,withDefaults,useAttrs,useSlots,useCssModule,useCssVars,EffectScope,effectScope,getCurrentScope,onScopeDispose,useId,resolveDynamicComponent,normalizeProps,withModifiers,vShow";
currentImportsGlobalVue = new Set(importingModules.split(","));
const vueGlobalPlugin = {
    name: "vue-global",
    setup(build: any) {
        build.onResolve({ filter: /^vue$/ }, async (args: any) => {
            let source = await fs.promises.readFile(args.importer, "utf8");

            const matchingImports =
                source.match(/import\s*{\s*([^}]*)\s*}\s*from\s*["']vue["']/) ||
                [];
            // console.log(matchingImports);

            if (matchingImports[1]) {
                importingModules = matchingImports[1] + "," + importingModules;
                for (const imp of importingModules.split(",")) {
                    currentImportsGlobalVue.add(imp.trim());
                }
            }
            return {
                path: args.path,
                namespace: "vue-global",
            };
        });

        build.onLoad({ filter: /.*/, namespace: "vue-global" }, () => {
            return {
                contents: `
            export const { ${[...currentImportsGlobalVue].join(",")} } = window.vue;
            export default window.vue;
            `,
                loader: "js",
            };
        });
    },
};

async function buildProdFiles(): Promise<void> {
    const args = parseArgs();
    const outputDir = path.resolve(process.cwd(), args.output);
    const pluginPath = path.resolve(process.cwd(), args.plugin);
    const mainPath = path.join(pluginPath, "main.ts");

    await buildFrontendFiles(outputDir);

    console.log(`[page-compiler] Compiling pages from: ${pluginPath}`);
    console.log(`[page-compiler] Output directory: ${outputDir}`);

    if (!fs.existsSync(mainPath)) {
        console.error(`[page-compiler] Entry point not found: ${mainPath}`);
        process.exit(1);
    }

    await fs.promises.mkdir(outputDir, { recursive: true });

    const mainJsPath = path.join(outputDir, "main.js");
    const pluginPagesJsPath = path.join(outputDir, "plugin-pages.js");

    if (fs.existsSync(mainJsPath)) {
        await fs.promises.rename(mainJsPath, pluginPagesJsPath);
        console.log(`[page-compiler] Renamed main.js -> plugin-pages.js`);
    }

    console.log(`[page-compiler] Build complete`);
}

export async function buildFrontendFiles(
    outputDir: string | boolean,
    pluginDir?: string,
) {
    const args = parseArgs();
    const pluginPath = path.resolve(process.cwd(), pluginDir ?? args.plugin);
    const mainPath = path.join(pluginPath, "main.ts");

    const buildOptions: esbuild.BuildOptions = {
        entryPoints: [mainPath],
        bundle: true,
        format: "esm",
        target: "es2020",
        platform: "browser",
        sourcemap: outputDir == false ? undefined : false,
        minify: outputDir == false ? false : true,
        write: outputDir == false ? false : undefined,
        outfile: outputDir == false ? ".temp/bundle.js" : undefined,
        outdir: typeof outputDir == "string" ? outputDir : undefined,
        plugins: [
            tailwindCssPlugin(pluginPath),
            vueGlobalPlugin,
            Vue({ sourceMap: false }),
        ],
        alias: {
            vue: path.join(
                compilerNodeModules,
                "vue",
                "dist",
                "vue.esm-bundler.js",
            ),
        },
        loader: {
            ".css": "css",
        },
        external: ["vue"],
    };

    return await esbuild.build(buildOptions);
}
