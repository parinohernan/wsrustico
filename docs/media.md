# On-demand image pipeline (W4b)

This document describes how the desktop renders image messages now that W4a
indexes bounded media metadata. It is the companion to
[app-index.md](app-index.md); the index stores metadata, this pipeline fetches
and displays bytes.

## Scope

Images only. Audio, video, documents and stickers stay as metadata cards. There
is no upload or forward path. The only disk write is an explicit, audited export
of a downloaded image (see [Save original](#save-original-export)); previews stay
in memory. Restricted content (view-once and disappearing) never reaches this
module: it is excluded before the index, so there is no descriptor to click.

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
7. From the viewer, **Save original…** opens a panel with an editable absolute
   destination. Confirming is the explicit per-invocation consent; the session
   re-downloads under the same caps, writes the original bytes, appends one audit
   line, and reports the result. See [Save original](#save-original-export).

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
| Export destination | absolute path, owner-only folder, new file only | `check_destination` |

`DownloadLimits::new` is mandatory: `Default::default()` is unbounded at the
media layer. The application bounds are the ones that apply.

## No key material at rest

Descriptors live in memory for the current session only. Media keys, direct
paths, URLs and hashes are never written to `index.db`, a file, a log or a status
message. Errors are coarse ("Image download failed", "Image is larger than
10 MB") and never echo the underlying URL or key. The cache is dropped when the
process exits, and entries are removed when their message is revoked or deleted.

The single exception is the explicit export in the next section: it writes the
downloaded original bytes to an owner-chosen path and an audit line that hashes
the chat JID and message id. No key, URL or direct SDK path is ever written.

## One network operation at a time

The session loop holds at most one in-flight operation (preview load or export).
A new request aborts the previous task and reports it as cancelled; leaving a
chat sends `MediaRequest::Cancel { chat }` and clears that chat's pending
spinner state. This prevents a burst of clicks, or rapid chat switching, from
queueing unbounded work. The newest request wins.

## Failure states

| State | Shown | Retry |
| --- | --- | --- |
| not connected | "Connect before loading media" status | after reconnect |
| declared oversize | "Image is larger than 10 MB" | no (card is inert) |
| download/decode error | status plus "tap to retry" hint | yes |
| superseded by a newer click | card returns to idle | yes |
| received before this session | "Image not available in this session" | no |
| corrupt or invalid buffer | "Image data was invalid" | yes |
| export destination exists | "Destination already exists" in the save panel | no, choose another name |
| export destination is a symlink or shared folder | exact reason in the save panel | no, edit the path |
| export audit not writable | "Audit log is not writable" | no, fix permissions |
| export download/network error | "Image download failed" in the panel | yes |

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
- Decoded buffers are bounded and dropped on eviction. Previews leave nothing on
  disk; the only written file is an explicit export plus its audit line.

## Save original (export)

**Save original…** writes exactly the bytes `Client::download` returns: original
dimensions and encoding, not the 1600 px preview. It is not an upload and not a
bulk export.

1. The viewer opens a panel with an editable path, prefilled as
   `~/Pictures/wsrustico/<chat-local-part>-<id>.<ext>`. The extension comes from
   the declared mimetype (`jpg`, `png`, `webp`, `gif`, else `bin`).
2. Pressing **Save** is the explicit, per-invocation consent. The destination is
   visible and editable before that press; there is no silent or automatic save.
3. The path must be absolute. Its folder must exist or be creatable, be owned by
   the current user, and not be group/other writable. The file must not exist and
   must not be a symlink.
4. The file is created with `O_CREAT|O_EXCL` and mode `0600`, written, and
   `fsync`ed. A partial write is deleted. A missing export folder is created
   `0700`; an existing folder is never chmod'd.
5. One audit line is appended to `whatsapp-desktop-session/audit.log` (`0600`,
   append-only) **before** the UI reports success: timestamp, action, FNV-1a hash
   of the chat JID, FNV-1a hash of the message id, byte count, destination and
   `result=written|failed`. If the audit log cannot be opened, the export is
   refused so nothing is written unlogged. If the audit write fails after the
   file exists, the error names the destination; that file is never silently
   unlogged.

Overwrites are refused on purpose: replacing an existing file would destroy data
without a separate confirmation. Choose a new name instead.

## Verification status

Automated, fixture-driven coverage:

- PNG and JPEG decode within bounds; corrupt and empty bytes error without
  panicking.
- Declared oversize is rejected before any download.
- Descriptor cache evicts oldest and drops a chat.
- Preview projection only offers images; failed/ready states project correctly.
- UI preview cache evicts beyond 12 and drops pending state on chat change.
- Destination checks reject existing files, symlinks and group/other-writable
  folders; a missing folder is created `0700`.
- Export writes mode `0600` and refuses to overwrite; audit lines are
  append-only, hash the identifiers and never contain the raw JID or message id.

**Not yet verified:** a real image download or export from an approved test
account on Linux. The account is not available in this environment, so the
end-to-end network path, the actual wire/plaintext enforcement by the SDK, the
30 s timeout under a slow link, and accessibility of the card, viewer and save
panel (screen reader, focus, zoom) remain **manually unverified**. Do not claim
those as proven until audited against a real account per `gui_plan.md` G4.

## Not implemented: save original to disk

Saving the original-resolution file is an **export**, not a preview. Per
[policy.md](policy.md#export) it requires explicit per-invocation consent, a
declared destination, destination ownership/permission checks and an audit
record, and it would raise the memory/decode ceiling while adding a media cache
that currently does not exist. The viewer above deliberately stays in memory;
original-file export is a separate, policy-gated unit.
