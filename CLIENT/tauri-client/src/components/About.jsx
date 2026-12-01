import { useEffect, useState } from "react";
import { getVersion } from "@tauri-apps/api/app";
import { openUrl } from "@tauri-apps/plugin-opener";
import { useI18n } from "../i18n";

const projectUrl = "https://github.com/soubhagyajit/Android-Webcam-Project";
const licenseUrl = `${projectUrl}?tab=GPL-3.0-1-ov-file`;

function About() {
  const { t } = useI18n();
  const [version, setVersion] = useState(t("common.loading"));

  useEffect(() => {
    getVersion()
      .then(setVersion)
      .catch((error) => {
        console.error("Could not load app version:", error);
        setVersion("Unavailable");
      });
  }, []);

  const followLink = (url) => (event) => {
    event.preventDefault();
    openUrl(url).catch((error) => console.error("Could not open link:", error));
  };

  return (
    <main className="min-h-screen bg-slate-950 text-slate-100 flex flex-col items-center justify-center p-8 text-center">
      <h1 className="text-2xl font-semibold">{t("about.title")}</h1>
      <p className="mt-2 text-sm text-slate-400">{t("about.version", { version })}</p>
      <p className="mt-1 text-sm text-slate-400">{t("about.author")}</p>

      <section className="mt-6 text-center">
        <div className="flex flex-col gap-2 text-sm">
          <a className="text-brand-400 hover:text-brand-300 underline underline-offset-4" href={projectUrl} onClick={followLink(projectUrl)}>{t("about.github")}</a>
          <a className="text-brand-400 hover:text-brand-300 underline underline-offset-4" href={licenseUrl} onClick={followLink(licenseUrl)}>{t("about.license")}</a>
        </div>
      </section>

      <section className="mt-6 text-center">
        <h2 className="text-xs font-semibold uppercase tracking-wider text-slate-400">{t("about.acknowledgments")}</h2>
        <p className="mt-1 text-xs text-slate-500">{t("about.thanks")}</p>
        <div className="mt-2 flex flex-col gap-2 text-sm">
          <a className="text-brand-400 hover:text-brand-300 underline underline-offset-4" href="https://github.com/tshino/softcam" onClick={followLink("https://github.com/tshino/softcam")}>{t("about.softcam")}</a>
          <a className="text-brand-400 hover:text-brand-300 underline underline-offset-4" href="https://github.com/pedroSG94" onClick={followLink("https://github.com/pedroSG94")}>{t("about.rootencoder")}</a>
        </div>
      </section>
    </main>
  );
}

export default About;
