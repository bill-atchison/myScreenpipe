// screenpipe — AI that knows everything you've seen, said, or heard
// https://screenpipe.com
import { expect, it, vi } from "vitest";
import { SEARCH_SNIPPETS_TOOL, searchSnippets } from "./search-snippets";

it("searches snippets with filters and formats them", async () => {
  const api = vi.fn().mockResolvedValue(Response.json({ data: [
    { id: 7, title: "Count clipboard rows", language: "sql", created_at: "2026-11-28T19:00:00Z",
      app_name: "MultiTerminal", window_title: "MultiTerminal — myScreenpipe", tags: ["sql", "clipboard"],
      description: "Counts clipboard events.", content: "SELECT COUNT(*) FROM ui_events;" },
  ] }));
  const r = await searchSnippets({ q: "clipboard", language: "sql", start_time: "2026-11-28T00:00:00Z", limit: 5 }, api);
  const p = new URL(`http://h${api.mock.calls[0][0]}`);
  expect(p.pathname).toBe("/snippets");
  expect(p.searchParams.get("q")).toBe("clipboard");
  expect(p.searchParams.get("language")).toBe("sql");
  expect(p.searchParams.get("limit")).toBe("5");
  expect(p.searchParams.get("start_time")).toBeTruthy();
  const text = r.content[0].text;
  expect(text).toContain("#7 Count clipboard rows [sql]");
  expect(text).toContain("from: MultiTerminal · MultiTerminal — myScreenpipe");
  expect(text).toContain("SELECT COUNT(*) FROM ui_events;");
  expect(SEARCH_SNIPPETS_TOOL.annotations?.readOnlyHint).toBe(true);
});

it("explains an empty result and a refused client", async () => {
  const empty = vi.fn().mockResolvedValue(Response.json({ data: [] }));
  expect((await searchSnippets({}, empty)).content[0].text).toContain("Code snippets is turned on");
  const refused = vi.fn().mockResolvedValue(new Response("{}", { status: 403 }));
  await expect(searchSnippets({}, refused)).rejects.toThrow("not available");
});

it("rejects bad input before calling the API", async () => {
  const api = vi.fn();
  await expect(searchSnippets({ limit: 500 }, api)).rejects.toThrow("limit");
  await expect(searchSnippets({ q: 3 }, api)).rejects.toThrow("q must");
  await expect(searchSnippets({ extra: 1 }, api)).rejects.toThrow("Unknown");
  expect(api).not.toHaveBeenCalled();
});
