// screenpipe — AI that knows everything you've seen, said, or heard
// https://screenpipe.com

import { afterEach, describe, expect, it, vi } from "vitest";

vi.mock("@/lib/app-entitlement", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@/lib/app-entitlement")>()),
  hasAppEntitlement: () => true,
}));

import {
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
