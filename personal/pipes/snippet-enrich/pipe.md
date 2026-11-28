---
schedule: every 15m
enabled: true
effort: low
preset:
- codex
- claude code
- screenpipe-cloud
timeout: 300
icon: ✂️
title: Snippet enrich
description: Gives new code snippets a title, a description and tags
template: true
---

# Job

Give each new code snippet a short title, a one-sentence description and a few tags, so William can find it later. Snippets are code he copied; screenpipe saves them in its snippets store.

Use only the local API at `http://localhost:3030`, sending `Authorization: Bearer $SCREENPIPE_LOCAL_API_KEY`. Do not read this machine's files or other apps' data.

# Steps

1. `GET /snippets?unenriched=true&limit=20`. If none come back, stop.
2. For each snippet, read `content`, `language`, `app_name`, `window_title`, `browser_url` and `document_path`, then `PUT /snippets/<id>` with:
   ```json
   {"title": "...", "description": "...", "tags": ["..."], "language": "..."}
   ```
   - **title:** what the code does, under 60 characters, e.g. "Count clipboard events with raw_sql" or "Rebase branch onto origin/main".
   - **description:** one plain sentence on what it does and when you'd reuse it. Mention the project or tool if the source makes it clear.
   - **tags:** 2 to 5 short lowercase tags: the language or tool (`sql`, `bash`, `git`, `rust`), the topic (`clipboard`, `migration`), and `project:<name>` only when the window title or path names a project (`dtpos`, `canopy`, `myscreenpipe`, `multiterminal`).
   - **language:** keep the given value unless it is clearly wrong; then send the correct lowercase name.
3. Never copy secrets, tokens or passwords from the content into the title, description or tags. If a snippet looks like it contains one, title it "Snippet (contains a credential)" and use the tag `credential`, so William can find and delete it.
4. Do one PUT per snippet. If a PUT fails, skip that snippet; the next run retries it.
