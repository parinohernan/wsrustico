# On-demand image pipeline (W4b)

This document describes how the desktop renders image messages now that W4a
indexes bounded media metadata. It is the companion to
[app-index.md](app-index.md); the index stores metadata, this pipeline fetches
and displays bytes.

## Scope

Images only. Audio, video, documents and stickers stay as metadata cards. There
is no upload, forward, save-to-disk or export path. Restricted content
(view-once and disappearing) never reaches this module: it is excluded before
the index, so there is no descriptor to click.

The flow is:

1. The index stores `kind`, `caption`, `mimetype`, `media_length`, `width` and
   `height`. The GUI renders a card for every non-text row.
2. For image rows a card also offers **Tap to view image**. Nothing is fetched
   while the list renders.
3. A click sends one `MediaRequest::Load { chat, id }` to the session loop.
4. The session downloads with explicit limits, decodes off the runtime thread,
   downscales, and returns a bounded RGBA buffer as `UiEvent::MediaReady`.
5. The UI builds a Slint `Image` and swaps the card for the preview.
6. Clicking a loaded preview opens a full-window, in-memory viewer. It shows the
   same bounded 1600 px buffer at window size; it does not re-download. Close or
   a backdrop click dismisses it.

## Ceilings

| Bound | Value | Where |
| --- | --- | --- |
| Wire and plaintext download | 10 MiB each | `DownloadLimits::new` |
| Declared length precheck | rejects above 10 MiB before the network | `check_declared_length` |
| Download timeout | 30 s | `tokio::time::timeout` |
| Descriptor retention | 512, FIFO eviction | `MediaCache` |
| Decode edge | 4096 px per side | `image::Limits` |
| Decode allocation | 64 MiB | `image::Limits::max_alloc` |
| Preview edge | 1600 px, shrink only | `thumbnail` when an edge exceeds it |
| Concurrent downloads | 1 | session media arm |
| UI preview cache | 12 entries, LRU | `PreviewCache` |

`DownloadLimits::new` is mandatory: `Default::default()` is unbounded at the
media layer. The application bounds are the ones that apply.

## No key material at rest

Descriptors live in memory for the current session only. Media keys, direct
paths, URLs, hashes and bytes are never written to `index.db`, a file, a log or
a status message. Errors are coarse ("Image download failed", "Image is larger
than 10 MB") and never echo the underlying URL or key. The cache is dropped when
the process exits, and entries are removed when their message is revoked or
deleted.

## One download at a time

The session loop holds at most one in-flight download. A new click aborts the
previous task and reports its card as retryable-cancelled; leaving a chat sends
`MediaRequest::Cancel { chat }` and clears that chat's pending spinner state.
This prevents a burst of clicks, or rapid chat switching, from queueing
unbounded work. The newest request wins.

## Failure states

| State | Shown | Retry |
| --- | --- | --- |
| not connected | "Connect before loading media" status | after reconnect |
| declared oversize | "Image is larger than 10 MB" | no (card is inert) |
| download/decode error | status plus "tap to retry" hint | yes |
| superseded by a newer click | card returns to idle | yes |
| received before this session | "Image not available in this session" | no |
| corrupt or invalid buffer | "Image data was invalid" | yes |

A non-retryable failure is not re-requested by a click, so a card that can never
succeed does not churn the pipeline.

## Restart limitation

Only messages seen while the app runs keep a descriptor. After a restart the
metadata card remains from the index, but the image cannot be downloaded because
the key material is intentionally not persisted. The card explains this instead
of offering a dead button. Re-fetching on restart would require storing key
material, which policy forbids.

## Privacy and policy

- Deny-by-default `media` grants in `src/application/policy.rs` still gate any
  non-GUI consumer; the desktop owner is full-access.
- The pipeline never bypasses the restricted-content exclusion. A view-once or
  disappearing image has no indexed row and therefore no descriptor.
- Decoded buffers are bounded and dropped on eviction; nothing is left on disk
  to audit or clean.

## Verification status

Automated, fixture-driven coverage:

- PNG and JPEG decode within bounds; corrupt and empty bytes error without
  panicking.
- Declared oversize is rejected before any download.
- Descriptor cache evicts oldest and drops a chat.
- Preview projection only offers images; failed/ready states project correctly.
- UI preview cache evicts beyond 12 and drops pending state on chat change.

**Not yet verified:** a real image download from an approved test account on
Linux. The account is not available in this environment, so the end-to-end
network path, the actual wire/plaintext enforcement by the SDK, the 30 s timeout
under a slow link, and accessibility of the card and full-window viewer (screen
reader, focus, zoom) remain **manually unverified**. Do not claim those as proven
until audited against a real account per `gui_plan.md` G4.

## Not implemented: save original to disk

Saving the original-resolution file is an **export**, not a preview. Per
[policy.md](policy.md#export) it requires explicit per-invocation consent, a
declared destination, destination ownership/permission checks and an audit
record, and it would raise the memory/decode ceiling while adding a media cache
that currently does not exist. The viewer above deliberately stays in memory;
original-file export is a separate, policy-gated unit.
