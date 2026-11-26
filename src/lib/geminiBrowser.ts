import { invoke } from "@tauri-apps/api/core";

export function isDesktopShell() {
  return typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
}

/** Open the logged-in browser, ask Gemini, and return the reply text. */
export async function runGeminiBrowserScout(prompt: string): Promise<string> {
  if (!isDesktopShell()) {
    throw new Error("The browser scout runs in the Daylight desktop app.");
  }
  let text: string;
  try {
    text = await invoke<string>("run_gemini_browser_scout", { prompt });
  } catch (error) {
    const message = typeof error === "string" && error.trim()
      ? error.trim()
      : error instanceof Error && error.message.trim()
        ? error.message.trim()
        : "Gemini did not return a briefing.";
    throw new Error(message);
  }
  if (!text.trim()) {
    throw new Error("Gemini returned an empty reply.");
  }
  return text;
}
