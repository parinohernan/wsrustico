# GUI plan: understandable, accessible local chat

The Slint window should make committed, authorized chat state legible without becoming the session owner or a second database. This plan depends on [main architecture and gates](main_plan.md), especially W1–W4; CLI and MCP use the same service through their own [CLI](cli_plan.md) and [MCP](mcp_plan.md) adapters.

## Baseline and intended flow

Today `src/main.rs` contains the Slint component, SDK Bot, and in-memory chat state. It shows only live observed text; non-text can create a chat row but has no media bubble. History sync contributes chat identifiers only, restart loses messages and drafts, and a full 256-item event queue can silently drop live UI observations. The existing send button submits text to an observed person/group chat; a successful SDK return is not remote delivery.

Target user path:

1. Open the app; see pairing/connecting/offline states and whether the index is complete for any particular source (usually it is not).
2. Select an authorized chat; load a bounded first page from the app index, then page earlier records on demand.
3. Recognize text, image/audio/video metadata, caption and available thumbnail without downloading full media on list render.
4. Request an image explicitly; see size, failure, privacy or expiry status without freezing scrolling. Later, opt into audio/video playback once budgets and platform support are qualified.
5. Compose and deliberately send text; preserve the draft on failure or unknown outcome and display distinct API-accepted versus confirmed-delivery state.

The first render may contain only a subset of previously received messages. Use explicit labels such as “Indexed messages” and a source-coverage hint; do not label it “All messages” unless history import is separately proven. A chat may exist without an indexed body, and a media message may have metadata but no downloadable bytes.

## UI/service contract

| Screen element | Service data and behavior | Failure or empty state |
| --- | --- | --- |
| Connection banner | Owner lifecycle: locked, pairing, connected, retrying, offline; QR only in trusted local GUI. | Distinguish owner unavailable from no chats; never serialize pairing QR to logs/IPC clients by default. |
| Chat list | Page authorized chats with last-known activity and source coverage flags. | Explain no authorized chats vs no observed chats vs waiting for sync. |
| Conversation | Stable paged `(chat,sender,id)` keyed rows; timestamps/direction, kind and caption. | Explicit placeholders for missing history, unavailable payload, deleted/expired/restricted items; preserve scroll anchor across inserts. |
| Media card | Kind, caption, thumbnail availability/size; no auto-fetch full image. | Cancelled, too large, unsupported and expired are separate states; no raw media URL in UI error or log. |
| Composer | Chat-specific draft, validation, deliberate send intent, policy check and result ID. | Do not clear on timeout/unknown; show status lookup instead of auto-retry. |

Projection updates must be replayable from the index and bounded independently of ingest. Do not treat `try_send` to the GUI as delivery or storage. If UI event coalescing drops a notification, reread the indexed page on focus/reconnect; expose lag rather than implying completeness. Private-chat scope and restricted-content checks belong to the service and apply even when navigation state is stale.

On owner restart, keep an offline view of committed authorized records if policy permits; do not enable send until the service reports readiness. Explicitly invalidate an open conversation on permission revocation. If the owner cannot migrate the index, display a recoverable error instead of silently recreating a blank inbox.

## Visual and interaction design

- Three responsive regions: chats, conversation, composer; at narrow widths show one primary region with clear back navigation. Keep readable contrast, clear focus state, distinct inbound/outbound styling, and message content selectable without leaking to telemetry.
- Pairing, disconnected, pending send, API accepted, delivery observed, failed, and unknown should use text plus visual cues (not color alone). Display a source-coverage explanation near history so a missing bubble is not interpreted as deletion.
- Media cards show labeled kind and caption independently. Thumbnail is optional and must not act as a covert full-resolution download. Never render view-once/disappearing content or export it until [policy](main_plan.md#safety-and-product-policy) explicitly permits the exact behavior; default to unavailable placeholders.
- Keyboard: navigate chat list, messages and composer; Enter/shortcut sends only when deliberate and focus/IME semantics are verified; Escape closes preview. Provide visible focus, screen-reader-friendly labels/status announcements where Slint/platform APIs permit; verify actual Linux accessibility behavior before claiming support.
- Avoid flashing message order or scrolling away while new events arrive. Display send attempt state tied to an idempotency key, not an optimistic delivered checkmark.

### Visual review scenarios

| Scenario | Expected observable behavior |
| --- | --- |
| Empty first session | Pairing state, then a useful “waiting for indexed chats” state; QR never persists to logs. |
| Reconnect after gap | Existing rows remain visible, coverage indicator says what is missing, no duplicate bubble on replay. |
| Message with caption | Kind label and caption render even before any media download; preview remains a separate action. |
| Send returns unknown | Draft and request ID remain visible; no success or delivered badge, and no automatic retry. |
| Chat grant revoked | Conversation content vanishes immediately from the view; back navigation and policy error are clear. |

## Media and performance boundaries

The pinned SDK `Client::download` needs an explicit `DownloadLimits`; `Default::default()` is unbounded at the media layer. Plan an on-demand image pipeline with explicit wire/plaintext caps, streaming-adapter verification, bounded concurrent work, decode dimensions/pixels/memory/CPU/time, and cancel-on-chat-change. Reject over-budget content with an explanation; clean partial files; throttle thumbnails/cache and evict according to retention rules. Do not decode on the Slint event loop or allocate full-resolution media while listing chats.

Audio/video playback is **later**, not a prerequisite for image metadata or text. Qualify platform codecs/backend, progressive behavior, seek, cancellation, resource ceilings, audio focus, accessibility, and cache/expiry rules separately before exposing play controls. No media send/upload is planned here.

Memory budgets must account separately for compressed download bytes, decoded pixel buffers and Slint image copies. Keep a small visible window rather than creating thousands of component rows; verify scroll position, input latency and decode cancellation under synthetic bursts. A device or codec unavailable on one Linux installation should degrade to metadata, not block text navigation.

## Milestones, evidence, rollback

| Slice / dependency | Acceptance criteria and test plan (not results) | Rollback boundary |
| --- | --- | --- |
| G1 indexed chat projection (W1/W2) | Offline synthetic index reload after restart, chat paging and stable ordering; UI notification loss triggers refresh, no duplicate bubbles. Component/model tests plus manual Linux UI smoke. | Restore old in-memory projection only as an explicitly degraded mode; keep index untouched. |
| G2 visual states/accessibility (G1) | Pairing/offline/unknown send and missing-history states distinguishable; keyboard, focus, zoom, contrast, reduced-motion and screen-reader behavior checked on qualified Linux environment. | Revert presentation, not service authorization or persistence. |
| G3 media metadata (W2 + privacy policy) | Text/image/audio/video labels and captions from synthetic fixtures, no network activity on list open, restricted items hidden. | Hide media cards; leave index and service policies in force. |
| G4 on-demand images (G3 + W3 coverage review) | Explicit click only, download/decode caps, cancellation, oversized/corrupt media, cache eviction and no UI stall in fixture-driven tests; manual approved test account only if needed. | Disable previews/download jobs; purge partial cache safely, retain chat records. |
| G5 playback (later, G4 budgets) | Per-platform playback, cancel/seek, limits and expiry behavior verified before release. | Disable player without removing text/image metadata. |

Keep tests and GUI-facing documentation in each slice. Capture focused test command/result and manual runtime outcome during implementation; this document reports none. Windows is not qualified by Linux checks.

## Open GUI decisions

- Which retention/expiry rules govern drafts, thumbnails and cached images? Resolve at W0/W2.
- What image caps and cache quotas are acceptable on supported Linux machines? Benchmark before G4.
- Which Slint accessibility features work on the chosen backend? Validate on target systems; do not assume a widget implies screen-reader support.
