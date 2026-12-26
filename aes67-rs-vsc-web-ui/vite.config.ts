import { defineConfig } from "vite";
import solid from "vite-plugin-solid";
import { VitePWA } from "vite-plugin-pwa";
import { existsSync, readdirSync, readFileSync } from "node:fs";

/** Development dependencies whose code still ends up in the build: the service worker. */
const BUNDLED_DEV_DEPENDENCIES = [
  "workbox-core",
  "workbox-precaching",
  "workbox-routing",
  "workbox-strategies",
];

/**
 * Texts that packages come without: `<package>.txt`, with `__` for the slash of a scoped package,
 * and `solid-icons/<set>.txt` for each icon set that is used.
 */
const STORED_LICENSES = new URL("./licenses/", import.meta.url);

const LICENSE_FILE = /^(un)?licen[sc]e|^copying|^copyright|^notice/i;

/** The icon sets of solid-icons the web UI uses. They have their own licences. */
function iconSets(): string[] {
  const src = new URL("./src/", import.meta.url);
  const imports = readdirSync(src, { recursive: true, encoding: "utf8" })
    .filter((file) => /\.tsx?$/.test(file))
    .flatMap((file) => [
      ...readFileSync(new URL(file, src), "utf8").matchAll(
        /["']solid-icons\/(\w+)["']/g,
      ),
    ]);
  return [...new Set(imports.map((it) => it[1]))].sort();
}

/** Fails if there is no text, so that a missing one is noticed when the web UI is built. */
function storedLicense(name: string): string {
  const file = new URL(`${name}.txt`, STORED_LICENSES);
  if (!existsSync(file)) {
    throw new Error(
      `No licence text found for ${name}, add it as licenses/${name}.txt`,
    );
  }
  return readFileSync(file, "utf8");
}

/** The libraries the web UI is built from and their licence texts, for the About page. */
function libraries() {
  const lock = JSON.parse(
    readFileSync(new URL("./package-lock.json", import.meta.url), "utf8"),
  ) as {
    packages: Record<
      string,
      { version: string; license?: string; dev?: boolean }
    >;
  };
  const texts: string[] = [];
  const licenseFile = (file: string, content: string) => {
    if (!texts.includes(content)) {
      texts.push(content);
    }
    return { file, text: texts.indexOf(content) };
  };
  const licenseFiles = (path: string, name: string) => {
    const dir = new URL(`./${path}/`, import.meta.url);
    const files = readdirSync(dir)
      .filter((file) => LICENSE_FILE.test(file))
      .sort()
      .map((file) => licenseFile(file, readFileSync(new URL(file, dir), "utf8")));
    if (files.length === 0) {
      files.push(
        licenseFile("LICENSE", storedLicense(name.replace("/", "__"))),
      );
    }
    if (name === "solid-icons") {
      for (const set of iconSets()) {
        files.push(
          licenseFile(`Icon set "${set}"`, storedLicense(`${name}/${set}`)),
        );
      }
    }
    return files;
  };
  const libraries = Object.entries(lock.packages)
    .filter(([path]) => path !== "")
    .map(([path, { version, license, dev }]) => {
      const name = path.slice(
        path.lastIndexOf("node_modules/") + "node_modules/".length,
      );
      const url = `https://www.npmjs.com/package/${name}`;
      return { path, name, version, license: license ?? null, url, dev };
    })
    .filter((it) => !it.dev || BUNDLED_DEV_DEPENDENCIES.includes(it.name))
    .map(({ path, dev: _, ...library }) => ({
      ...library,
      texts: licenseFiles(path, library.name),
    }))
    .sort((a, b) => a.name.localeCompare(b.name));
  return { libraries, texts };
}

export default defineConfig({
  define: { __WEB_UI_LIBRARIES__: JSON.stringify(libraries()) },
  plugins: [
    solid(),
    VitePWA({
      registerType: "autoUpdate",
      // links to the REST API open what it responds with, not the web UI
      workbox: { navigateFallbackDenylist: [/^\/api\//] },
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
