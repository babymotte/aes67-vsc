import { defineConfig } from "vite";
import solid from "vite-plugin-solid";
import { VitePWA } from "vite-plugin-pwa";
import { readFileSync } from "node:fs";

/** Development dependencies whose code still ends up in the build: the service worker. */
const BUNDLED_DEV_DEPENDENCIES = [
  "workbox-core",
  "workbox-precaching",
  "workbox-routing",
  "workbox-strategies",
];

/** The libraries the web UI is built from, for the About page. */
function libraries() {
  const lock = JSON.parse(
    readFileSync(new URL("./package-lock.json", import.meta.url), "utf8"),
  ) as {
    packages: Record<
      string,
      { version: string; license?: string; dev?: boolean }
    >;
  };
  return Object.entries(lock.packages)
    .filter(([path]) => path !== "")
    .map(([path, { version, license, dev }]) => {
      const name = path.slice(
        path.lastIndexOf("node_modules/") + "node_modules/".length,
      );
      const url = `https://www.npmjs.com/package/${name}`;
      return { name, version, license: license ?? null, url, dev };
    })
    .filter((it) => !it.dev || BUNDLED_DEV_DEPENDENCIES.includes(it.name))
    .map(({ dev: _, ...library }) => library)
    .sort((a, b) => a.name.localeCompare(b.name));
}

export default defineConfig({
  define: { __WEB_UI_LIBRARIES__: JSON.stringify(libraries()) },
  plugins: [
    solid(),
    VitePWA({
      registerType: "autoUpdate",
      injectRegister: "auto",
      devOptions: {
        enabled: true,
      },
      includeAssets: ["icon_round.svg", "icon_maskable.svg"],
      manifest: {
        short_name: "AES67 VSC",
        name: "AES67 Virtual Sound Card",
        icons: [
          {
            src: "icon_round.svg",
            sizes: "any",
            type: "image/svg+xml",
            purpose: "any",
          },
          {
            src: "icon_maskable.svg",
            sizes: "any",
            type: "image/svg+xml",
            purpose: "maskable",
          },
        ],
        display: "standalone",
        theme_color: "#337ab7",
        background_color: "#3b3b3bff",
      },
    }),
  ],
  server: {
    proxy: {
      "/api": {
        target: "http://127.0.0.1:43567",
        changeOrigin: true,
      },
      "/ws": {
        target: "ws://127.0.0.1:43567",
        ws: true,
        rewriteWsOrigin: true,
      },
    },
  },
});
