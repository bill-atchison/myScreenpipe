// screenpipe — AI that knows everything you've seen, said, or heard
// https://screenpipe.com

import { afterEach, describe, expect, it, vi } from "vitest";

vi.mock("@/lib/app-entitlement", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@/lib/app-entitlement")>()),
  hasAppEntitlement: () => true,
}));

import {
  applyPersonalLocalAudio,
  applyProCloudAudioDefaults,
  createDefaultSettingsObject,
} from "@/lib/hooks/use-settings";

const paidUser = () => {
  const settings = createDefaultSettingsObject();
  settings.audioTranscriptionEngine = "whisper-large-v3-turbo-quantized";
  settings.meetingLiveTranscriptionProvider = "selected-engine";
  settings.user = { token: "session-token" } as any;
  return settings;
};

describe("Pro cloud audio defaults", () => {
  afterEach(() => vi.unstubAllEnvs());

  it("never switches a personal build to Screenpipe Cloud", () => {
    vi.stubEnv("NEXT_PUBLIC_SCREENPIPE_PERSONAL_BUILD", "1");
    const settings = applyProCloudAudioDefaults(paidUser());
    expect(settings.audioTranscriptionEngine).toBe("whisper-large-v3-turbo-quantized");
    expect(settings.meetingLiveTranscriptionProvider).toBe("selected-engine");
  });

  it("still applies upstream's defaults without the flag", () => {
    vi.stubEnv("NEXT_PUBLIC_SCREENPIPE_PERSONAL_BUILD", "");
    const settings = applyProCloudAudioDefaults(paidUser());
    expect(settings.audioTranscriptionEngine).toBe("screenpipe-cloud");
    expect(settings.meetingLiveTranscriptionProvider).toBe("screenpipe-cloud");
  });
});

describe("personal build: saved cloud audio choices", () => {
  afterEach(() => vi.unstubAllEnvs());

  it.each([
    ["screenpipe-cloud", "screenpipe-cloud"],
    ["deepgram", "deepgram-live"],
  ])("rewrites engine %s and live provider %s once", (engine, provider) => {
    vi.stubEnv("NEXT_PUBLIC_SCREENPIPE_PERSONAL_BUILD", "1");
    const settings = createDefaultSettingsObject();
    settings.audioTranscriptionEngine = engine;
    settings.meetingLiveTranscriptionProvider = provider;

    expect(applyPersonalLocalAudio(settings)).toBe(true);
    expect(settings.audioTranscriptionEngine).toBe("whisper-large-v3-turbo-quantized");
    expect(settings.meetingLiveTranscriptionProvider).toBe("selected-engine");
    expect(applyPersonalLocalAudio(settings)).toBe(false);
  });

  it("rewrites an OpenAI-compatible engine only when its endpoint is off loopback", () => {
    vi.stubEnv("NEXT_PUBLIC_SCREENPIPE_PERSONAL_BUILD", "1");
    const withEndpoint = (endpoint: string | undefined) => {
      const settings = createDefaultSettingsObject();
      settings.audioTranscriptionEngine = "openai-compatible";
      settings.openaiCompatibleEndpoint = endpoint;
      applyPersonalLocalAudio(settings);
      return settings.audioTranscriptionEngine;
    };
    for (const remote of ["https://api.openai.com/v1", "http://192.168.1.5:8080", "", "nope"]) {
      expect(withEndpoint(remote), remote).toBe("whisper-large-v3-turbo-quantized");
    }
    for (const local of [undefined, "http://127.0.0.1:8080", "http://localhost:9000", "http://[::1]:8080"]) {
      expect(withEndpoint(local), String(local)).toBe("openai-compatible");
    }
  });

  it("keeps local choices", () => {
    vi.stubEnv("NEXT_PUBLIC_SCREENPIPE_PERSONAL_BUILD", "1");
    const settings = createDefaultSettingsObject();
    settings.audioTranscriptionEngine = "parakeet";
    settings.meetingLiveTranscriptionProvider = "disabled";
    expect(applyPersonalLocalAudio(settings)).toBe(false);
    expect(settings.audioTranscriptionEngine).toBe("parakeet");
    expect(settings.meetingLiveTranscriptionProvider).toBe("disabled");
  });

  it("leaves an unflagged build alone", () => {
    vi.stubEnv("NEXT_PUBLIC_SCREENPIPE_PERSONAL_BUILD", "");
    const settings = createDefaultSettingsObject();
    settings.audioTranscriptionEngine = "screenpipe-cloud";
    expect(applyPersonalLocalAudio(settings)).toBe(false);
    expect(settings.audioTranscriptionEngine).toBe("screenpipe-cloud");
  });
});
