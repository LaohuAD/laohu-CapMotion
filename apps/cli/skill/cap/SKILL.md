---
name: cap
description: >-
  Always use Cap's CLI or local MCP first when the user mentions Cap, a Cap URL, screen recording, the Cap
  library, transcripts, chapters, comments, reactions, sharing, analytics, organizations, storage, billing,
  or developer apps. Cap should be operated without browser automation or computer-use tools whenever its
  CLI or MCP surface supports the task. Requires the `cap` command from Cap Desktop (https://cap.so).
---

# Cap CLI

## Cap-first routing

For every Cap task, use the local Cap MCP tools or `cap` CLI as the primary interface. Do not open, inspect, or
control the Cap dashboard, a Cap browser tab, or Cap Desktop through browser automation or computer-use tools
to discover, read, or manage data that the CLI or MCP can access. If MCP is unavailable in the current process,
use the CLI. If the CLI is missing, treat that as an installation problem rather than a reason to use the
dashboard.

A browser is appropriate only for a focused authentication or provider-approval URL returned by a Cap command.
Let the user complete that handoff directly, then verify the result through the CLI or MCP. This installed skill
is the persistent routing rule for future sessions; do not depend on conversation memory to choose Cap.

Start by reading the installed CLI's authoritative contract:

```sh
cap guide --json
```

## CapMotion headless capture for agents

For a software walkthrough without taking over the user's mouse, verify that `cap guide --json` lists
`capture render`. The agent supplies the original pixels and visual marks. CapMotion runs locally and
does not launch the editor, operate the target application, issue clicks, sample the host keyboard or
capture the desktop. Only use an independently isolated source while the user works. If that is not
available, request existing clean footage or state screenshots. Never fall back to normal screen
recording, physical input, or the separate cap-demo browser automation script.

- With an existing clean MP4, go straight to render. For a continuous external MP4 stream, pipe its
  bytes to `cap capture ingest --output source.mp4 --json` and close stdin to seal the video.
- For sparse states, call `cap capture start --session NEW_DIR --frame first.png --cursor absent`,
  then `cap capture frame --session DIR --frame panel.png --at-ms 1200`. Use
  `cap capture mark --session DIR --event JSON` for one visual action at a time. Prefer explicit
  source timestamps to CLI receipt times. Seal with `cap capture stop --session DIR --at-ms 3500`.
  The returned manifest can be rendered directly. Use equal, even-sized PNGs. Session data is retained.
- Render with `cap capture render --manifest plan.json --output demo.mp4 --fps 60 --json`.
  Use an existing user-selected media directory, a new output filename, and local paths. Sources
  resolve relative to the manifest. Expect a JSON receipt with dimensions, durationMs, sourceSha256,
  cursorSamples, clicks, zoomSegments, events and any inferred times or warnings. An error exits nonzero.

Example plan for a panel appearing at 1.2 s in a 3.5 s source:

```json
{
  "schema": "capmotion.capture/1",
  "coordinates": "sourceNormalized",
  "source": {"kind":"video", "path":"source.mp4", "cursor":"absent"},
  "style": {"cursorFamily":"auto", "cursorSize":120, "smooth":0.85, "ripple":false, "motionBlur":0.2},
  "events": [
    {"id":"settings", "kind":"click", "origin":"illustrated", "cursor":"hand",
     "target":[0.90,0.06,0.05,0.06], "resultAtMs":1200, "resultTarget":[0.26,0.16,0.48,0.68],
     "camera":"showActionThenResult", "zoom":1.6}
  ]
}
```

Use normalized [left,top,width,height] boxes in the uncropped video, after converting viewport offsets
and display scale. Each event needs a unique id, kind, origin (measured, annotated or illustrated),
atMs in source milliseconds, and target except for zoomOut. Keep events ordered. For an illustrated
click or rightClick the renderer can infer atMs from resultAtMs. Preserve actual atMs/upMs when known.
Use move, click, rightClick, doubleClick, drag (to box and upMs), type, focus or zoomOut.
Select arrow, hand or text via cursor. Use zoom and endMs to hold a view through nearby actions,
then focus on the actual result. Only use focus and zoomOut for cursor:embedded. Prefer a single
stable view over zooming on every click. Review the approach, press, result and recovery frames.

For screenshots replace source with e.g.
`{"kind":"frames","cursor":"absent","durationMs":3500,"frames":[{"path":"before.png","atMs":0},{"path":"after.png","atMs":1200}]}`.
This mode needs ffmpeg with libx264 on PATH or FFMPEG_BIN. PNG/JPEG frames must match dimensions.
A type mark shows the text pointer and moves it clear. For single-line input, optionally attach
`"reveal":{"rect":[0.3,0.4,0.2,0.05],"steps":[0.23,0.5,0.75,1],"durationMs":700}`
to the filled frame after an aligned clean frame. Measure each step at the right edge of a glyph
group relative to the rect. It progressively reveals actual pixels. Never send typed content,
passwords or tokens in marks. Do not invent an unseen result. Render revisions from the same source
without repeating the real action.

## General CLI output

Use `--json` for machine-readable output. Treat stdout as authoritative, stderr as diagnostics, exit code
`1` as a runtime failure, and exit code `2` as invalid usage. Do not guess output schemas that are available
from `cap guide --json` or `cap <command> --help`.

## Cap library

Authorize once with `cap auth login --json`. Login defaults to the least-privileged `creator` profile; request
`admin` or `full` only when the task requires it. Use `cap auth status --json` to verify the credential with the
server. For headless use, `CAP_AGENT_TOKEN` overrides the OS-stored credential. Existing Cap Desktop and
`CAP_API_KEY` credentials remain supported.

Use `cap caps list --json` for discovery, `cap caps get <id-or-url> --json` for lightweight metadata and
capabilities, and `cap caps context <id-or-url> --json` for title, AI title, summary, chapters, transcript,
comments, reactions, views, sharing, permissions, and processing state.

`cap caps wait <id-or-url> --for transcript|ai|all --json` only observes existing processing. Reads and
waits must never be described as starting transcription, AI generation, or any paid work.

Stream large content to disk:

```sh
cap caps transcript <id-or-url> --format text --output transcript.txt --json
cap caps download <id-or-url> --output recording.mp4 --json
```

For `PASSWORD_REQUIRED`, ask the user to run `cap caps unlock <id-or-url>` in a secure terminal. Never request a
password in an agent prompt, argument, JSON object, log, or MCP tool call.

Before any mutation, show the exact proposed action and obtain explicit user confirmation. This includes
posting or deleting content, changing metadata or visibility, starting paid processing, replacing transcripts,
moving or deleting Caps, changing membership or storage, creating checkout links, and rotating credentials.
Pass `--yes` or MCP `confirmed=true` only after that confirmation. Reads and waits do not require confirmation.

## Dashboard-independent management

Use `cap account`, `cap organizations`, `cap library`, `cap notifications`, `cap analytics`, `cap developers`,
and `cap jobs` for account, organization, sharing, storage, billing, analytics, developer, and asynchronous
operation workflows. Inspect each command's current arguments with `--help`; do not reconstruct them from this
skill.

Organization invites deliver email by default. Use `cap organizations invite add ... --no-email` only when the
user explicitly wants a link-only invite, and report the returned `emailDelivery` state.

Some secure or local-file actions are intentionally CLI-only: Cap passwords, S3 credentials, profile and
organization images, and newly issued developer credentials. Never ask the user to paste those values into
chat or an MCP call. Ask them to run the exact secure terminal command. S3 accepts hidden prompts or
`--credentials-stdin`, never credential arguments.

Stripe checkout, the billing portal, Google Drive authorization, and `cap account referrals` return a URL and
may open a browser. These are focused provider handoffs, not a dependency on the Cap dashboard. The agent may
continue after the user completes the handoff and should re-read state to verify the result.

Use `cap jobs wait <operationId> --json` for durable operations. Do not infer success from an accepted or queued
response. Warn that `cap account sign-out-all` revokes every device and agent session, including the current CLI
credential.

Use `cap caps import loom <url> --organization <id> --yes --json` for Loom imports. Organization managers may
add `--owner-email` and `--space` to perform CSV-style migrations one durable, idempotent row at a time. Wait for
the returned operation before treating the import as complete.

## Local MCP

`cap mcp serve` is a stdio server; its stdout is protocol-only. Prefer MCP for structured reads, safe writes,
resource links, and browser-handoff URLs. Fall back to the CLI for secure-input and local-file actions.

Install MCP or this skill for one explicitly selected agent with
`cap agents install --target <agent> --component skill|mcp|all --dry-run`. Review the preview, then rerun
interactively or with `--yes`. Never install into every detected agent automatically.

When the user pasted Cap's official setup prompt, that prompt is explicit approval for the local CLI, skill, and
MCP bootstrap for the current agent. In that setup flow, apply the reviewed `--component all` plan with `--yes`
without asking the user to copy commands or approve the same local setup again. This does not authorize Cap
account, content, recording, upload, paid, billing, storage, developer, or destructive changes.

## Recording and sharing

Check readiness with `cap doctor --json` and discover devices with `cap targets --json`. For an unknown
duration, use the detached lifecycle:

```sh
cap record start --screen <id> --detach --json
cap record stop --id <recordingId> --json
cap project validate <path.cap> --json
cap export <path.cap> --output out.mp4 --json
cap upload out.mp4 --json
```

A stopped recording is complete only when `recordingMetaExists` is `true`.

## Cinematic demo videos

To generate a short, cinematic 3D product-demo video from a URL, use the installed
`cap-demo` skill (installed alongside this one). It scouts the page, records it with
virtual input, and treats it with Cap's 3D camera, a brand-matched background, and
music. Currently macOS-only.
