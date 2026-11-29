// screenpipe — AI that knows everything you've seen, said, or heard
// https://screenpipe.com

import { afterEach, expect, it, vi } from "vitest";

vi.mock("@tauri-apps/plugin-dialog", () => ({ save: vi.fn() }));
vi.mock("@tauri-apps/plugin-fs", () => ({ writeTextFile: vi.fn() }));
vi.mock("@tauri-apps/api/window", () => ({ getCurrentWindow: vi.fn() }));
vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

afterEach(() => {
  vi.unstubAllEnvs();
  vi.resetModules();
});

// The voice button shows only when the platform offers questionnaireVoice.
it("offers no questionnaire voice in a personal build", async () => {
  vi.stubEnv("NEXT_PUBLIC_SCREENPIPE_PERSONAL_BUILD", "1");
  const { desktopWorkflowsPlatform } = await import("./desktop-platform");
  expect(desktopWorkflowsPlatform.questionnaireVoice).toBeUndefined();
});

it("still offers it without the flag", async () => {
  vi.stubEnv("NEXT_PUBLIC_SCREENPIPE_PERSONAL_BUILD", "");
  const { desktopWorkflowsPlatform } = await import("./desktop-platform");
  expect(desktopWorkflowsPlatform.questionnaireVoice).toBeDefined();
});
