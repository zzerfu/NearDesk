import { getCurrentWindow } from "@tauri-apps/api/window";
import { type ThemePreference, isTauri, onThemeBroadcast } from "./api";

export const THEME_CACHE_KEY = "neardesk.theme";

const mediaQuery = window.matchMedia("(prefers-color-scheme: dark)");

export function parseThemePreference(raw: string | null | undefined): ThemePreference {
  if (raw === "system" || raw === "dark" || raw === "light") return raw;
  return "light";
}

export function readCachedTheme(): ThemePreference {
  try {
    return parseThemePreference(localStorage.getItem(THEME_CACHE_KEY));
  } catch {
    return "light";
  }
}

export function bindAuxWindowThemeSync(): void {
  let pref: ThemePreference = readCachedTheme();
  let nativeTheme: "light" | "dark" | null = null;

  const apply = (): void => {
    const effective =
      pref === "light" || pref === "dark"
        ? pref
        : (nativeTheme ?? (mediaQuery.matches ? "dark" : "light"));
    document.documentElement.dataset.theme = effective;
  };

  apply();

  mediaQuery.addEventListener("change", () => {
    nativeTheme = null;
    if (pref === "system") apply();
  });

  window.addEventListener("storage", (event) => {
    if (event.key === THEME_CACHE_KEY) {
      pref = parseThemePreference(event.newValue);
      apply();
    }
  });

  if (isTauri) {
    const win = getCurrentWindow();
    void win
      .theme()
      .then((t) => {
        if (t && pref === "system") {
          nativeTheme = t;
          apply();
        }
      })
      .catch(() => undefined);
    void win
      .onThemeChanged(({ payload }) => {
        nativeTheme = payload;
        if (pref === "system") apply();
      })
      .catch(() => undefined);
    void onThemeBroadcast((next) => {
      pref = parseThemePreference(next);
      try {
        localStorage.setItem(THEME_CACHE_KEY, pref);
      } catch {
        /* 忽略存储受限 */
      }
      apply();
    });
  }
}
