import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useState,
} from "react";
import { load } from "@tauri-apps/plugin-store";
import en from "./en";
import zh from "./zh";

const DICTS = { en, zh };
const STORAGE_KEY = "awc-language";

function flatten(source, prefix = "", target = {}) {
  for (const [key, value] of Object.entries(source)) {
    const path = prefix ? `${prefix}.${key}` : key;
    if (value && typeof value === "object") flatten(value, path, target);
    else target[path] = value;
  }
  return target;
}

const FLAT = Object.fromEntries(
  Object.entries(DICTS).map(([code, dict]) => [code, flatten(dict)]),
);

function detectLanguage() {
  try {
    const stored = localStorage.getItem(STORAGE_KEY);
    if (stored && DICTS[stored]) return stored;
  } catch {
    // localStorage is not available in every webview context
  }
  const nav = typeof navigator !== "undefined" ? navigator.language || "" : "";
  return /^zh\b/i.test(nav) ? "zh" : "en";
}

function interpolate(template, vars) {
  if (!vars) return template;
  return template.replace(/\{(\w+)\}/g, (match, name) =>
    vars[name] === undefined || vars[name] === null ? match : String(vars[name]),
  );
}

const I18nContext = createContext(null);

export function I18nProvider({ children }) {
  const [language, setLanguage] = useState(detectLanguage);
  const [ready, setReady] = useState(false);

  // settings.json is shared with the other windows, so the choice made in the
  // main window is what the About / Installer webviews read on startup.
  useEffect(() => {
    let disposed = false;
    (async () => {
      try {
        const store = await load("settings.json", { autoSave: false });
        const saved = await store.get("language");
        if (!disposed && DICTS[saved]) setLanguage(saved);
      } catch (error) {
        console.warn("Could not load the language preference:", error);
      } finally {
        if (!disposed) setReady(true);
      }
    })();
    return () => {
      disposed = true;
    };
  }, []);

  const changeLanguage = useCallback(
    async (next) => {
      if (!DICTS[next] || next === language) return;
      setLanguage(next);
      try {
        localStorage.setItem(STORAGE_KEY, next);
      } catch {
        // ignore: the store below is the durable copy
      }
      try {
        const store = await load("settings.json", { autoSave: false });
        await store.set("language", next);
        await store.save();
      } catch (error) {
        console.warn("Could not save the language preference:", error);
      }
    },
    [language],
  );

  const t = useCallback(
    (key, vars) => {
      const value = FLAT[language]?.[key] ?? FLAT.en?.[key] ?? key;
      return interpolate(value, vars);
    },
    [language],
  );

  const value = useMemo(
    () => ({ language, setLanguage: changeLanguage, t, ready }),
    [language, changeLanguage, t, ready],
  );

  return <I18nContext.Provider value={value}>{children}</I18nContext.Provider>;
}

export function useI18n() {
  const context = useContext(I18nContext);
  if (!context) throw new Error("useI18n must be used inside an I18nProvider");
  return context;
}
