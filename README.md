# wsrustico

A small Linux desktop WhatsApp chat prototype built with [Slint](https://slint.dev/)
and the [whatsapp-rust SDK](https://github.com/oxidezap/whatsapp-rust). This is an
app-only repository: the protocol implementation remains upstream, pinned as a
Git dependency in `Cargo.toml` and `Cargo.lock`.

## Run

Install Rust 1.95 or newer, use an X11 or Wayland desktop with system fonts, then:

```sh
cargo run --locked
```

Scan the QR code using **WhatsApp → Linked devices**. Select an observed chat
to read text received while the app is running. To reply, type a message and
click **Send**. Close the window to shut down the session.

The app creates `whatsapp-desktop-session/session.db` relative to the working
directory. It contains account credentials: keep it private and never commit,
share, or upload it. The directory is restricted to the current user on Unix.
Only one app process can own this session at a time. A second launch fails with
"session already owned by another process"; close the first app and retry.
The private `owner.lock` file may remain after exit and does not need deletion.

The sidebar list of chat identifiers is saved to
`whatsapp-desktop-session/chats.txt` and restored on startup, because the SDK
delivers history sync only once per linked device. When that file is missing,
the list is rebuilt once from the SDK's local message store; those entries
expire with the stored message secrets, so the list is a snapshot rather than a
permanent inbox.

## Scope and limitations

- History sync lists conversation identifiers, not previous message bubbles.
  Message bodies and drafts are not persisted in the UI.
- Text is displayed and replies are supported for observed person and group
  chats; a successful send API response does not confirm remote delivery.
- Image messages render as a metadata card. An explicit click downloads one
  image under fixed limits (10 MiB wire/plaintext, 30 s, 4096 px decode, 1600 px
  preview, one download at a time) and keeps it in memory only. Clicking a loaded
  image opens a full-window viewer; **Save original…** writes the original bytes
  to an editable absolute path with explicit consent and appends an audit line to
  `whatsapp-desktop-session/audit.log` (no keys or URLs). Audio, video, documents
  and stickers remain metadata cards. Images received before a restart cannot be
  re-downloaded because keys are not stored. See [docs/media.md](docs/media.md).
- The in-memory view holds at most 5,000 chats, 100 messages per chat, and 2,048
  characters per text. The bounded event queue may drop events under load.
  This is not a complete inbox.

The app source originated in the upstream `examples/desktop` prototype and
uses the upstream MIT-licensed SDK. Review Slint's licensing requirements
before distributing a binary; no distribution approval is implied here.
