import { lifeStoryForPrompt } from "../data/lifeStory";
import type { Goal } from "./firebase";
import { isDesktopShell, runGeminiBrowserScout } from "./geminiBrowser";
import { openExternal } from "./openExternal";

export type OpportunityKind = "opening" | "publication" | "event" | "signal" | "news" | "plan" | "other";

export type Opportunity = {
  id: string;
  goalId: string;
  goalTitle: string;
  kind: OpportunityKind;
  title: string;
  summary: string;
  whyItMatters: string;
  nextSteps: string[];
  url?: string;
  source?: string;
};

export type MorningBriefing = {
  date: string;
  generatedAt: string;
  summary: string;
  nextActions: string[];
  opportunities: Opportunity[];
  sourcesNote: string;
  source: "gemini-app" | "gemini-api" | "openalex" | "local" | "empty";
};

export type MorningPlanContext = {
  weekday: string;
  schedule: { time: string; endTime?: string; title: string; location?: string }[];
  tasks: { title: string; priority: string; context: string; done: boolean }[];
  habits: { title: string; done: boolean }[];
};

const AUTO_BRIEFING_KEY = "daylight-morning-briefing-day";
const SCOUT_MODELS = ["gemini-3.5-flash", "gemini-3.5-flash-lite", "gemini-3.8-flash"];

const STORAGE_KEY = "daylight-briefings";
export const GEMINI_APP_URL = "https://gemini.google.com/app";

type PaperHit = {
  goalId: string;
  goalTitle: string;
  title: string;
  url: string;
  date: string;
  authors: string;
};

type ScoutJson = {
  summary?: string;
  nextActions?: string[];
  opportunities?: Array<{
    goalId?: string;
    goalTitle?: string;
    kind?: string;
    title?: string;
    summary?: string;
    whyItMatters?: string;
    nextSteps?: string[] | string;
    url?: string;
    source?: string;
  }>;
};

function splitList(value: string) {
  return value.split(/[,;\n]/).map((part) => part.trim()).filter(Boolean);
}

export function readBriefings(): Record<string, MorningBriefing> {
  try {
    return JSON.parse(localStorage.getItem(STORAGE_KEY) ?? "{}") as Record<string, MorningBriefing>;
  } catch {
    return {};
  }
}

export function readBriefing(date: string) {
  return readBriefings()[date] ?? null;
}

export function writeBriefing(briefing: MorningBriefing) {
  const all = readBriefings();
  all[briefing.date] = briefing;
  localStorage.setItem(STORAGE_KEY, JSON.stringify(all));
}

export function morningBriefingDoneFor(date: string) {
  try {
    return localStorage.getItem(AUTO_BRIEFING_KEY) === date;
  } catch {
    return false;
  }
}

export function markMorningBriefingDone(date: string) {
  localStorage.setItem(AUTO_BRIEFING_KEY, date);
}

export function goalScoutTargets(goals: Goal[]) {
  return goals.filter((goal) => goal.status === "active" && (
    goal.watchQueries.length > 0 || goal.people.length > 0 || Boolean(goal.title.trim())
  ));
}

function describeGoalsBlock(goals: Goal[]) {
  return goals.map((goal) => {
    const watches = goal.watchQueries.length ? goal.watchQueries.join("; ") : "(none)";
    const people = goal.people.length ? goal.people.join("; ") : "(none)";
    const steps = goal.subSteps.length ? goal.subSteps.join("; ") : "(none)";
    return [
      `Goal id: ${goal.id}`,
      `Title: ${goal.title}`,
      `Domain: ${goal.domain || "unspecified"}`,
      `Deadline: ${goal.deadline || "none"}`,
      `Watch queries: ${watches}`,
      `People / labs / orgs: ${people}`,
      `Sub-steps: ${steps}`,
      `Notes: ${goal.notes || "(none)"}`,
    ].join("\n");
  }).join("\n\n");
}

function describePlanBlock(plan?: MorningPlanContext) {
  if (!plan) return "No local schedule or task list was attached.";
  const events = plan.schedule.length
    ? plan.schedule.map((event) => (
      `- ${event.time}${event.endTime ? `–${event.endTime}` : ""} ${event.title}${event.location ? ` · ${event.location}` : ""}`
    )).join("\n")
    : "- Nothing fixed on the calendar.";
  const tasks = plan.tasks.filter((task) => !task.done);
  const taskLines = tasks.length
    ? tasks.map((task) => `- [${task.priority}] ${task.title} (${task.context})`).join("\n")
    : "- No open tasks.";
  const habits = plan.habits.filter((habit) => !habit.done);
  const habitLines = habits.length
    ? habits.map((habit) => `- ${habit.title}`).join("\n")
    : "- Habits for today are done, or none are saved.";
  return [
    `Weekday: ${plan.weekday}`,
    "Fixed schedule:",
    events,
    "Open tasks (red = do first, yellow = soon, green = can wait):",
    taskLines,
    "Habits still open today:",
    habitLines,
  ].join("\n");
}

/** Prompt for the automatic morning briefing. */
export function buildGeminiNewsPrompt(
  goals: Goal[],
  today: string,
  lifeStory = "",
  plan?: MorningPlanContext,
  storyMaxChars = 14_000,
) {
  const active = goalScoutTargets(goals);
  const goalBlock = active.length
    ? describeGoalsBlock(active)
    : "No active long-term goals yet. Brief from the schedule and open tasks only.";
  const story = lifeStoryForPrompt(lifeStory, storyMaxChars);

  return [
    `Today is ${today}. What should I do today, in order?`,
    "Use only the schedule and tasks below. Keep fixed calendar blocks as they are.",
    "Start with red tasks. Skip anything that is not listed.",
    "Do not search the web. Do not invent news, URLs, meetings, or faculty promises.",
    "",
    "Today's plan:",
    describePlanBlock(plan),
    "",
    "Long-term goals:",
    goalBlock,
    "",
    "Background, short:",
    story || "(none)",
    "",
    "Answer in one JSON object and nothing else:",
    '{"summary":"2-4 sentences","nextActions":["step 1","step 2"],"opportunities":[]}',
    "Put today's moves in nextActions. Leave opportunities empty unless a listed task is worth opening as a plan.",
  ].join("\n");
}

async function fetchOpenAlexPapers(goals: Goal[]): Promise<PaperHit[]> {
  const hits: PaperHit[] = [];
  const active = goalScoutTargets(goals).slice(0, 4);

  await Promise.all(active.map(async (goal) => {
    const query = [...goal.watchQueries, ...goal.people, goal.title].filter(Boolean).slice(0, 3).join(" ");
    if (!query.trim()) return;
    try {
      const fromYear = new Date().getFullYear() - 1;
      const url = new URL("https://api.openalex.org/works");
      url.searchParams.set("search", query);
      url.searchParams.set("per_page", "3");
      url.searchParams.set("sort", "publication_date:desc");
      url.searchParams.set("filter", `from_publication_date:${fromYear}-01-01`);
      url.searchParams.set("mailto", "daylight-local@example.com");

      const response = await fetch(url.toString());
      if (!response.ok) return;
      const data = await response.json() as {
        results?: Array<{
          display_name?: string;
          publication_date?: string;
          id?: string;
          doi?: string;
          authorships?: Array<{ author?: { display_name?: string } }>;
          primary_location?: { landing_page_url?: string };
        }>;
      };
      for (const work of data.results ?? []) {
        const link = work.primary_location?.landing_page_url
          || (work.doi ? `https://doi.org/${work.doi.replace(/^https?:\/\/doi\.org\//, "")}` : work.id)
          || "";
        hits.push({
          goalId: goal.id,
          goalTitle: goal.title,
          title: work.display_name ?? "Untitled paper",
          url: link,
          date: work.publication_date ?? "",
          authors: (work.authorships ?? [])
            .map((item) => item.author?.display_name)
            .filter(Boolean)
            .slice(0, 4)
            .join(", "),
        });
      }
    } catch {
      // OpenAlex is best-effort.
    }
  }));

  return hits;
}

function extractJson(text: string): ScoutJson {
  const fenced = text.match(/```(?:json)?\s*([\s\S]*?)```/);
  const raw = fenced?.[1]?.trim() ?? text.trim();
  const start = raw.indexOf("{");
  const end = raw.lastIndexOf("}");
  if (start === -1 || end === -1) throw new Error("Response was not JSON. Copy Gemini’s JSON reply and paste it again.");
  return JSON.parse(raw.slice(start, end + 1)) as ScoutJson;
}

function normalizeKind(value: string | undefined): OpportunityKind {
  const kind = (value ?? "other").toLowerCase();
  if (
    kind === "opening" || kind === "publication" || kind === "event"
    || kind === "signal" || kind === "news" || kind === "plan"
  ) {
    return kind;
  }
  return "other";
}

function normalizeSteps(value: string[] | string | undefined) {
  if (Array.isArray(value)) return value.map(String).map((step) => step.trim()).filter(Boolean);
  if (typeof value === "string") return splitList(value);
  return [];
}

function briefingFromJson(
  parsed: ScoutJson,
  today: string,
  source: MorningBriefing["source"],
  sourcesNote: string,
): MorningBriefing {
  const opportunities = (parsed.opportunities ?? []).slice(0, 8).map((item, index) => ({
    id: `${today}-${index}`,
    goalId: String(item.goalId ?? ""),
    goalTitle: String(item.goalTitle ?? ""),
    kind: normalizeKind(item.kind),
    title: String(item.title ?? "Opportunity"),
    summary: String(item.summary ?? ""),
    whyItMatters: String(item.whyItMatters ?? ""),
    nextSteps: normalizeSteps(item.nextSteps),
    url: item.url?.trim() || undefined,
    source: item.source?.trim() || undefined,
  }));

  return {
    date: today,
    generatedAt: new Date().toISOString(),
    summary: parsed.summary?.trim() || "Morning opportunity briefing ready.",
    nextActions: normalizeSteps(parsed.nextActions),
    opportunities,
    sourcesNote,
    source,
  };
}

/** Parse a Gemini app (or API) reply and save it as today’s briefing. */
export function importGeminiBriefing(rawText: string, today: string): MorningBriefing {
  const parsed = extractJson(rawText);
  const briefing = briefingFromJson(
    parsed,
    today,
    "gemini-app",
    "Imported from Gemini app (your subscription / Deep Research).",
  );
  writeBriefing(briefing);
  return briefing;
}

/** Copy the latest goal prompt and open Gemini in the browser. */
export async function launchGeminiNewsScout(prompt: string) {
  try {
    await navigator.clipboard.writeText(prompt);
  } catch {
    throw new Error("Could not copy the prompt to the clipboard. Allow clipboard access and try again.");
  }

  await openExternal(GEMINI_APP_URL);
}

async function callGeminiModel(model: string, prompt: string, withSearch: boolean) {
  const apiKey = import.meta.env.VITE_GEMINI_API_KEY;
  const controller = new AbortController();
  const timer = window.setTimeout(() => controller.abort(), 45_000);
  try {
    const response = await fetch(
      `https://generativelanguage.googleapis.com/v1beta/models/${model}:generateContent?key=${apiKey}`,
      {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        signal: controller.signal,
        body: JSON.stringify({
          contents: [{ role: "user", parts: [{ text: prompt }] }],
          ...(withSearch ? { tools: [{ google_search: {} }] } : {}),
          generationConfig: { temperature: 0.3 },
        }),
      },
    );
    const data = await response.json().catch(() => ({})) as {
      candidates?: Array<{ content?: { parts?: Array<{ text?: string }> } }>;
      error?: { message?: string };
    };
    const text = data.candidates?.[0]?.content?.parts?.map((part) => part.text ?? "").join("").trim() ?? "";
    return { ok: response.ok, status: response.status, text, message: data.error?.message ?? "" };
  } catch (error) {
    const aborted = error instanceof Error && error.name === "AbortError";
    return { ok: false, status: aborted ? 408 : 0, text: "", message: aborted ? "timed out" : "network error" };
  } finally {
    window.clearTimeout(timer);
  }
}

async function askGeminiScout(prompt: string) {
  const apiKey = import.meta.env.VITE_GEMINI_API_KEY;
  if (!apiKey) throw new Error("Gemini API key is not configured.");

  let lastError = "Gemini scout failed.";
  let allowSearch = true;

  for (const model of SCOUT_MODELS) {
    const attempts = allowSearch ? [true, false] : [false];
    for (const withSearch of attempts) {
      const result = await callGeminiModel(model, prompt, withSearch);
      if (result.ok && result.text) return { text: result.text, usedSearch: withSearch };
      if ((result.status === 400 || result.status === 429) && withSearch) {
        allowSearch = false;
        lastError = `Search was unavailable (${result.status}).`;
        continue;
      }
      if (result.status === 404) break;
      lastError = result.message
        ? `Gemini scout failed (${result.status || "network"}) on ${model}: ${result.message}`
        : `Gemini scout failed (${result.status || "network"}) on ${model}.`;
    }
  }

  throw new Error(lastError);
}

function localPlanBriefing(
  today: string,
  plan: MorningPlanContext | undefined,
  note: string,
): MorningBriefing {
  const events = plan?.schedule ?? [];
  const openTasks = (plan?.tasks ?? []).filter((task) => !task.done);
  const openHabits = (plan?.habits ?? []).filter((habit) => !habit.done);
  const nextActions = [
    ...events.slice(0, 4).map((event) => (
      `${event.time}${event.endTime ? `–${event.endTime}` : ""} ${event.title}${event.location ? ` · ${event.location}` : ""}`
    )),
    ...openTasks.slice(0, 5).map((task) => (
      task.priority === "red" ? `First: ${task.title}` : task.title
    )),
    ...openHabits.slice(0, 3).map((habit) => `Habit: ${habit.title}`),
  ];
  return {
    date: today,
    generatedAt: new Date().toISOString(),
    summary: events.length || openTasks.length
      ? `Today: ${events.length} scheduled block${events.length === 1 ? "" : "s"} and ${openTasks.length} open task${openTasks.length === 1 ? "" : "s"}.`
      : "Nothing is on today’s schedule yet. Add a class or a task and the next morning briefing will use it.",
    nextActions: nextActions.length ? nextActions : ["Add the one thing you actually need to finish today."],
    opportunities: openTasks.slice(0, 6).map((task, index) => ({
      id: `${today}-task-${index}`,
      goalId: "",
      goalTitle: "",
      kind: "plan" as const,
      title: task.title,
      summary: `${task.priority} priority · ${task.context}`,
      whyItMatters: task.priority === "red" ? "Marked do-first." : "Still open today.",
      nextSteps: [],
    })),
    sourcesNote: note,
    source: "local",
  };
}

let inflightScout: { key: string; promise: Promise<MorningBriefing> } | null = null;

export async function runMorningScout(
  goals: Goal[],
  today: string,
  lifeStory = "",
  plan?: MorningPlanContext,
): Promise<MorningBriefing> {
  if (inflightScout?.key === today) return inflightScout.promise;
  const promise = runMorningScoutNow(goals, today, lifeStory, plan).finally(() => {
    if (inflightScout?.key === today) inflightScout = null;
  });
  inflightScout = { key: today, promise };
  return promise;
}

async function runMorningScoutNow(
  goals: Goal[],
  today: string,
  lifeStory = "",
  plan?: MorningPlanContext,
): Promise<MorningBriefing> {
  const active = goalScoutTargets(goals);
  if (!import.meta.env.VITE_GEMINI_API_KEY) {
    const briefing = localPlanBriefing(
      today,
      plan,
      "Gemini key is missing, so this is today’s schedule and tasks only.",
    );
    writeBriefing(briefing);
    return briefing;
  }

  const papers = active.length
    ? await Promise.race([
      fetchOpenAlexPapers(active),
      new Promise<PaperHit[]>((resolve) => window.setTimeout(() => resolve([]), 8_000)),
    ])
    : [];
  const paperBlock = papers.length
    ? papers.map((paper) => (
      `- [${paper.goalTitle}] ${paper.title} (${paper.date}) by ${paper.authors || "unknown"} · ${paper.url}`
    )).join("\n")
    : "No recent papers attached.";

  const prompt = [
    buildGeminiNewsPrompt(goals, today, lifeStory, plan, isDesktopShell() ? 1_800 : 14_000),
    "",
    "Recent papers already found via OpenAlex. Mention one only if it should change today’s plan:",
    paperBlock,
  ].join("\n");

  try {
    let text: string;
    let source: MorningBriefing["source"];
    let sourcesNote: string;
    if (isDesktopShell()) {
      text = await runGeminiBrowserScout(prompt);
      if (text === "PASTED") {
        const briefing: MorningBriefing = {
          date: today,
          generatedAt: new Date().toISOString(),
          summary: "The prompt is in Gemini. It has not been sent.",
          nextActions: [],
          opportunities: [],
          sourcesNote: "pasted",
          source: "empty",
        };
        writeBriefing(briefing);
        return briefing;
      }
      source = "gemini-app";
      sourcesNote = "Submitted to a new Gemini tab.";
    } else {
      const api = await askGeminiScout(prompt);
      text = api.text;
      source = "gemini-api";
      sourcesNote = api.usedSearch
        ? "Written automatically from your plan, with a web search."
        : "Written automatically from your schedule, tasks, and goals.";
    }
    let briefing: MorningBriefing;
    try {
      briefing = briefingFromJson(extractJson(text), today, source, sourcesNote);
    } catch {
      briefing = {
        date: today,
        generatedAt: new Date().toISOString(),
        summary: text.slice(0, 1200),
        nextActions: [],
        opportunities: [],
        sourcesNote: `${sourcesNote} The reply was prose, so it is shown as the summary.`,
        source,
      };
    }
    writeBriefing(briefing);
    return briefing;
  } catch (error) {
    const reason = error instanceof Error ? error.message : "error";
    if (isDesktopShell()) {
      const briefing: MorningBriefing = {
        date: today,
        generatedAt: new Date().toISOString(),
        summary: reason,
        nextActions: [],
        opportunities: [],
        sourcesNote: "",
        source: "empty",
      };
      writeBriefing(briefing);
      return briefing;
    }
    const briefing = localPlanBriefing(
      today,
      plan,
      `Could not reach Gemini (${reason}). Showing today’s schedule and tasks.`,
    );
    if (papers.length) {
      briefing.opportunities = [
        ...briefing.opportunities,
        ...papers.slice(0, 3).map((paper, index) => ({
          id: `${today}-paper-${index}`,
          goalId: paper.goalId,
          goalTitle: paper.goalTitle,
          kind: "publication" as const,
          title: paper.title,
          summary: `Recent work${paper.authors ? ` by ${paper.authors}` : ""}${paper.date ? ` (${paper.date})` : ""}.`,
          whyItMatters: `Related to “${paper.goalTitle}”.`,
          nextSteps: [],
          url: paper.url || undefined,
          source: "OpenAlex",
        })),
      ].slice(0, 8);
    }
    writeBriefing(briefing);
    return briefing;
  }
}

export { splitList };
