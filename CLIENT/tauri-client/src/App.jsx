import "./App.css";
import Home from "./pages/Home";
import Installer from "./components/Installer";
import About from "./components/About";
import { BrowserRouter, Routes, Route } from "react-router-dom";
import {
  getCurrentWindow,
  Window,
} from "@tauri-apps/api/window";
import { CheckMenuItem, Menu, MenuItem, Submenu } from "@tauri-apps/api/menu";
import { emit } from "@tauri-apps/api/event";
import { exit, relaunch } from "@tauri-apps/plugin-process";
import { WebviewWindow } from "@tauri-apps/api/webviewWindow";
import { useEffect, useState } from "react";
import { load } from "@tauri-apps/plugin-store";
import { useI18n } from "./i18n";

function App() {
  const [isFirstRun, setIsFirstRun] = useState(null);
  const { t, language, setLanguage, ready } = useI18n();

  const setupMenu = async () => {
    // Tauri flips a check item before its action runs, so re-selecting the
    // current language would leave the tick on the wrong entry. Rebuilding the
    // menu puts it back.
    const pickLanguage = (code) => {
      if (language === code) {
        setupMenu();
        return;
      }
      setLanguage(code);
    };

    const settings = await load("settings.json", { autoSave: false });
    let showStats = await settings.get("showStats");
    if (typeof showStats !== "boolean") showStats = true;
    const showStatsItem = await CheckMenuItem.new({
      id: "show-stats",
      text: t("menu.showStats"),
      checked: showStats,
      action: async () => {
        showStats = !showStats;
        await showStatsItem.setChecked(showStats);
        await settings.set("showStats", showStats);
        await settings.save();
        await emit("stats-visibility-changed", { showStats });
      },
    });

    const languageMenu = await Submenu.new({
      id: "language",
      text: t("menu.language"),
      items: [
        await CheckMenuItem.new({
          id: "language-en",
          text: t("language.english"),
          checked: language === "en",
          action: () => pickLanguage("en"),
        }),
        await CheckMenuItem.new({
          id: "language-zh",
          text: t("language.chinese"),
          checked: language === "zh",
          action: () => pickLanguage("zh"),
        }),
      ],
    });

    const menu = await Menu.new({
      items: [
        {
          id: "file",
          text: t("menu.file"),
          items: [
            await MenuItem.new({
              id: "quit",
              text: t("menu.quit"),
              action: () => exit(0),
            }),
            await MenuItem.new({
              id: "restart",
              text: t("menu.restart"),
              action: () => relaunch(),
            }),
          ],
        },
        {
          id: "tools",
          text: t("menu.tools"),
          items: [
            showStatsItem,
            languageMenu,
            await MenuItem.new({
              id: "setup",
              text: t("menu.runSetup"),
              action: () => startAutoInstall(),
            }),
          ],
        },
        {
          id: "help",
          text: t("menu.help"),
          items: [
            await MenuItem.new({
              id: "about",
              text: t("menu.about"),
              action: () => openAboutWindow(),
            }),
          ],
        },
      ],
    });

    const mainWindow = await Window.getByLabel("main");
    if (mainWindow) {
      await menu.setAsWindowMenu(mainWindow);
    }
  };

  const openAboutWindow = async () => {
    const existing = await WebviewWindow.getByLabel("About");
    if (existing) {
      await existing.setFocus();
      return;
    }

    new WebviewWindow("About", {
      url: "/about",
      title: `About AWC`,
      width: 440,
      height: 540,
      center: true,
      resizable: false,
    });
  };
  // Rebuilding the menu on a language change is what keeps the native menu in
  // sync; `ready` covers the initial read of the saved preference.
  useEffect(() => {
    if (getCurrentWindow().label !== "main") return;
    setupMenu();
  }, [language, ready]);

  useEffect(() => {
    // App is mounted in each webview; only the main client owns the menu and setup flow.
    if (getCurrentWindow().label !== "main") return;

    const initStore = async () => {
      const store = await load("settings.json", { autoSave: false });
      const value = await store.get("isFirstRun")
      setIsFirstRun(value);
      // console.log("isFirstRun: ", value);
      if (value || value === undefined || value === null) {
        await store.set("isFirstRun", true);
        await startAutoInstall().then(async () => {
          await store.set("isFirstRun", false);
        });
      }
      else {
        // console.log("Not first run");
      }

      await store.save();
    };

    initStore();
  }, []);

  // weird tauri problem, you have to reapply menu after focus changed, because the event listeners transfers to the new window
  // and after closing that window, all the listeners are gone. The solutions I found was
  // - creating the menu is Rust and listen for events, or
  // - reapply the menu again.
  // If anyone know/find better approach, please let me know

  const startAutoInstall = async () => {
    console.log("Entered installer window creation.");
    const installerWindow = new WebviewWindow("Installer", {
      url: "/installer",
      width: 480,
      height: 640,
      center: true,
      decorations: false,
    });

    const existing = await Window.getByLabel("Installer");
    if (existing) {
      await existing.setFocus();
      return;
    }

    installerWindow.once("tauri://created", async () => {
      console.log("Installer window created");
    });

    installerWindow.once("tauri://error", (e) => {
      console.error("Failed to create installer window", e);
    });
    installerWindow.once("tauri://destroyed", () => {
      console.log("Installer closed");
      setupMenu();
    });
  };

  return (
    <BrowserRouter>
      <Routes>
        <Route path="/" element={<Home />} />
        <Route path="/installer" element={<Installer />} />
        <Route path="/about" element={<About />} />
      </Routes>
    </BrowserRouter>
  );
}

export default App;
