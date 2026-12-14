import { createEffect, createSignal } from "solid-js";

/** `system` follows the operating system's light/dark setting. */
export type Theme = "system" | "light" | "dark";

const STORAGE_KEY = "aes67-vsc-theme";

function storedTheme(): Theme {
  const stored = localStorage.getItem(STORAGE_KEY);
  return stored === "light" || stored === "dark" ? stored : "system";
}

const [theme, setTheme] = createSignal<Theme>(storedTheme());

/** Applies the selected theme to the document; render once at the root. */
export function ThemeApplier() {
  createEffect(() => {
    const t = theme();
    if (t === "system") {
      document.documentElement.removeAttribute("data-theme");
      localStorage.removeItem(STORAGE_KEY);
    } else {
      document.documentElement.setAttribute("data-theme", t);
      localStorage.setItem(STORAGE_KEY, t);
    }
  });
  return null;
}

const next: Record<Theme, Theme> = {
  system: "light",
  light: "dark",
  dark: "system",
};

const labels: Record<Theme, string> = {
  system: "Theme: system",
  light: "Theme: light",
  dark: "Theme: dark",
};

const icons: Record<Theme, string> = {
  system: "◐",
  light: "☀",
  dark: "☾",
};

/** Cycles through system → light → dark. */
export function ThemeToggle() {
  return (
    <button
      class="theme-toggle"
      title={`${labels[theme()]} (click to change)`}
      aria-label={labels[theme()]}
      onClick={() => setTheme(next[theme()])}
    >
      {icons[theme()]}
    </button>
  );
}
