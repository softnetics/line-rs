# line-rs

A Rust port of [LINEJS](https://github.com/evex-dev/linejs), an unofficial
client library for LINE. It covers login (QR code, email and password, auth
token), Letter Sealing (LINE's end-to-end encryption), chats and OpenChat,
LEGY push events, media upload and download, timeline posts, LIFF, and every
Thrift service in LINE's IDL.

It's the LINE backend of [LAAB](https://github.com/softnetics/laab), a LINE
client for macOS.

> [!WARNING]
> This is not an official LINE product. Using an unofficial client can break
> LINE's terms of service, and LINE can restrict or ban the account. Try it
> on an account you can afford to lose.

## Quick start

line-rs is not on crates.io. Add it from git (and pin a `rev` if you want
reproducible builds). It needs Rust 1.88 or newer.

```toml
[dependencies]
line-rs = { git = "https://github.com/softnetics/line-rs" }
tokio = { version = "1", features = ["full"] }
```

```rust
use line_rs::client::{login_with_qr, ClientEvent, InitOptions, ListenOptions, ReactionType};
use line_rs::storage::FileStorage;
use line_rs::Device;

#[tokio::main]
async fn main() -> line_rs::Result<()> {
    let init = InitOptions::new(Device::DesktopWin).storage(FileStorage::new("./storage.json")?);
    let client = login_with_qr(init, |url| println!("scan: {url}"), |pin| println!("PIN: {pin}")).await?;

    let mut events = client.subscribe();
    let _listen = client.listen(ListenOptions::default());
    while let Ok(event) = events.recv().await {
        if let ClientEvent::Message(m) = event {
            if m.text() == "!ping" {
                m.react(ReactionType::Nice).await?;
                m.reply("pong!").await?;
            }
        }
    }
    Ok(())
}
```

This prints a URL to open as a QR code and scan with LINE on your phone,
then a PIN to enter there. After that it answers every `!ping` with a
reaction and "pong!". The session is saved in `storage.json`, so keep that
file private.

[`examples/`](examples) has `ping`, `square_ping`, `raw_call`, and `test_ui`,
a local dashboard for the live tests (see
[`tests/LIVE_TESTING.md`](tests/LIVE_TESTING.md)).

## Modules

| Module | In LINEJS | What it does |
|---|---|---|
| `client` | `@evex/linejs` (`client/`) | `Client`, `TalkMessage`, `SquareMessage`, `Chat`, `User`, `Square`, `SquareChat`, LIFF, VOOM, profile |
| `base` | `@evex/linejs/base` | `BaseClient`: config, token, storage, events, request pipeline |
| `login` | `base/login` | QR (SQR v1, ForSecure v2), email and password (v1 `loginZ`, v3 `loginV2`), auth token |
| `e2ee` | `base/e2ee` | Letter Sealing keys, crypto for text, location and data messages, file crypto |
| `service` | `base/service` | 40 services and 400+ typed methods; any IDL method through `Service::call` |
| `push`, `polling` | `base/push`, `base/polling` | LEGY HTTP/2 push connection; `sync` and `fetchMyEvents` polling |
| `obs` | `base/obs` | media upload and download, plain and E2EE |
| `timeline` | `base/timeline` | posts, likes, comments |
| `rest` | none | Note extras, home profile and cover, URL preview, translation, Keep (404s now). Album writes are in `service::moa`. Reverse engineered from LINE for macOS and not verified |
| `request` | `base/request` | Thrift over HTTPS straight to the LEGY host, like the Android app. The old encrypted gateway (`gf.line.naver.jp/enc`) stays behind `LegyMode::Always`, but LINE no longer serves it |
| `grpc`, `protobuf` | none | unary and server-streaming gRPC over HTTP/2 to LEGY, and a hand-written protobuf codec |
| `thrift` | `base/thrift`, `@evex/linejs-types` | binary and compact protocols, IDL schema, dynamic `Value` |
| `storage` | `@evex/linejs/storage` | `MemoryStorage`, `FileStorage` (JSON, same format as LINEJS) |

### Calling any method

LINEJS generates about 60k lines of types and writers. line-rs embeds the
IDL (`resources/line.thrift`) instead and parses it once at runtime.
Arguments are encoded as `<method>_args` and replies decoded as
`<method>_result`, so every method in the IDL works without generated code.

```rust
use line_rs::tv;
let profile = base.talk().call("getProfile", tv!({"syncReason": "INTERNAL"})).await?;
println!("{}", profile["displayName"].as_str().unwrap_or(""));
```

Results are `line_rs::Value`: named fields, enums as variant names, and
strings that aren't valid UTF-8 as bytes. Index with `v["field"]`, or
deserialize into your own serde types with `value.deserialize_into::<T>()`.
For methods missing from the IDL, `BaseClient::request` takes and returns raw
wire values (`TValue`).

### Events

`BaseClient::subscribe()` yields `ClientEvent` (`QrCall`, `PinCall`, `Ready`,
`UpdateAuthToken`, `UpdateSyncData`, ...). `Client::subscribe()` yields
`Message`, `MessageEdit`, `Event`, `Talk` (typed read receipts, reactions,
unsends, calls, group membership, contacts), `SquareMessage` and
`SquareEvent`. `Client::listen` uses the push connection; set
`ListenOptions { polling: true, .. }` to poll instead.

### Logging in

`client::login_with_qr`, `login_with_password` and `login_with_auth_token`
take `InitOptions`. LINE shows the device's name in the phone's list of
logged-in devices; set it with `InitOptions::device_name`:

```rust
let init = InitOptions::new(Device::DesktopMac).device_name("LAAB on MacBook Air");
```

Without one, line-rs sends the computer's model (`hw.model` on macOS, such
as `Mac14,2`; the DMI product name on Linux), or `Mac`, `Windows PC` or
`Linux PC`. It sends the name as both `modelName`
and `systemName` and asks to stay logged in (`keepLoggedIn`).

QR and PIN logins check the Letter Sealing key chain against its
`hashKeyChain` before using it. A mismatch fails
with an E2EE error; a phone that can't share keys with this E2EE version
fails with `ErrorCode::E2eeInvalidVersion`.

### Errors

Every call returns `line_rs::Error`. Decide what to do with its helpers
rather than its text, which can change:

| Helper | True when | What an app usually does |
|---|---|---|
| `is_auth_dead()` | `AUTHENTICATION_FAILED`, `NOT_AUTHORIZED_DEVICE`, `NOT_AVAILABLE_USER`, a logout reason (`V3_TOKEN_CLIENT_LOGGED_OUT`, ...), a token refresh refused with `INVALID_REQUEST`, or the client was logged out | Show the login screen |
| `is_network()` / `is_timeout()` | No connection, a timeout, or a dropped connection (found anywhere in the source chain) | Retry later, show "offline" |
| `is_e2ee()` | An `E2EE_*` or `REFRESH_MEDIA_FLOW` code, a decrypt or self-check failure, missing keys | Explain Letter Sealing, suggest logging in again |
| `is_rate_limited()` | HTTP 429, `EXCESSIVE_ACCESS`, `CONGESTION_CONTROL`, `ABUSE_BLOCK`, ... | Back off |
| `is_server()` | HTTP 5xx, `INTERNAL_ERROR`, `SYSTEM_ERROR`, `SERVER_BUSY`, ... | Retry later |
| `http_status()` | The status of a failed HTTP call (media, REST, push) | |
| `error_code()` | The server's `TalkException` code as an `ErrorCode` | Match a specific case |
| `rejection()` | RelationService (friends, blocks, `findContact…V3`) refused the call: a `RejectionReason` such as `NOT_FOUND`, `SELF_CONTACT` or `TOO_MANY_FRIENDS`, a message LINE wrote for the user, or a server failure | Tell the user why |

```rust
use line_rs::ErrorCode;

match chat.send_message("hi").await {
    Err(e) if e.is_auth_dead() => show_login(),
    Err(e) if e.error_code() == Some(ErrorCode::NotAMember) => tell("you left this chat"),
    Err(e) if e.is_network() => retry_later(),
    Err(e) => tracing::warn!("send failed: {}", e.full_message()),
    Ok(_) => {}
}
```

`MUST_REFRESH_V3_TOKEN` is not `is_auth_dead()`: line-rs refreshes the
token and retries once by itself, and a failed refresh returns the
refresh's own error. `ErrorCode` covers the IDL's `ErrorCode` enum and the
newer codes such as `MESSAGE_NOT_EDITABLE`; anything else is
`ErrorCode::Unknown` with what the server sent. `Error::code()` still
returns the raw name.

reqwest leaves the cause out of its error message (a timeout reads only
"error sending request for url"). `Display` follows the Rust convention
and shows only the error's own message, so log `e.full_message()`, which
adds every source error.

## What line-rs adds to LINEJS

Compared with LINEJS at
[`4fc512a`](https://github.com/evex-dev/linejs/commit/4fc512a) (October 2026).

Session handling:

- Refreshes the v3 access token in the background once its refresh time
  has passed, retries with the server's retry policy and reports the new
  token (`Config::proactive_refresh` and
  `report_refreshed_token`, both on by default). LINEJS refreshes only
  after the server answers `MUST_REFRESH_V3_TOKEN`, which line-rs also
  handles.
- Recognizes more logout reasons (`V3_TOKEN_CLIENT_LOGGED_OUT` and others,
  not only `NOT_AUTHORIZED_DEVICE`) and emits `ClientEvent::KickedOut`.
- Fails over to the `legy-backup` host when a connection fails, and can go
  through an HTTP or SOCKS proxy.
- Logs in with a phone number and password.
- Typed errors: `ErrorCode` and `Error::is_auth_dead`, `is_network`,
  `is_e2ee` and other helpers, so apps don't match error text.
- Names the device honestly at login (`InitOptions::device_name`) and
  checks the login key chain's hash.
- The `link` module parses `line://` and `line.me/R/` links.

Messaging:

- `Chat::send_image`, `send_video`, `send_audio`, `send_file` and
  `send_contact` for one-to-one and group chats, encrypted with Letter
  Sealing when the chat uses it. In LINEJS's client only OpenChat has these.
- `ClientEvent::Talk` turns raw operations into typed events: read receipts,
  reactions, unsends, calls, group membership and contacts.
- Text and locations are encrypted first when the chat uses Letter Sealing
  for them; the chat's state is looked up once
  and stored. A send the server rejects with an `E2EE_*` code is tried up
  to 3 times with the same `reqSeq`, with the fix the error asks for:
  re-encrypt with fresh keys, register a new group key, reload our key, or
  send in plain text when encryption wasn't forced. LINEJS sends plain
  first and retries once with encryption on.
- E2EE media v2 integrity checks (HMAC over 128 KiB chunks) and the E2EE key
  exchange calls.

Reverse engineered from LINE for macOS 26.5, and not yet checked against the
live server:

- Thrift methods that LINEJS's IDL doesn't have: `editMessage`,
  `silentlyUnsendMessage`, `updatePinState`, `getPinnedChats`,
  `getMessagesByIds`, `getUserTicket`, `blockRelation`, `unblockRelation`,
  `getBlockDetails`, `logoutV2`, Premium product tiers and a few more. They
  are appended to the end of `resources/line.thrift`.
- REST calls: more Note calls (announcements, listing and deleting
  comments, reports, search), home profile and cover, URL previews, and
  translation. There is a Keep client too, but LINE's server now answers
  every Keep path with 404.
- Album writes: create, rename, delete and share albums, upload and delete
  photos, like photos. LINEJS can only download album photos.

Reverse engineered from LINE for Android 26.x, and not yet checked against
the live server:

- Friends and contacts: delete, favorite, hide and rename friends, look up
  by ticket, sync the address book, and list blocked users and bots,
  recommended users and added bots.
- The message request box, accepting or rejecting request chats, and
  muting a chat.
- LINE Calendar over gRPC (`client::calendar`): list calendars and their
  events, and create, update and delete events (no recurrence, invitees,
  reminders or RSVP yet).

## Compatibility with LINEJS

- Thrift output is byte for byte the same. The golden vectors in `tests/`
  were generated with LINEJS and node's `thrift` package.
- Storage keys and JSON formats match, so a LINEJS `storage.json` (tokens,
  certificates, E2EE keys, reqseq) can be reused.

## What has been tested

The offline tests cover the Thrift codecs, the crypto and the request
pipeline. Much of the newer API (editing and unsending messages, pins, E2EE
media, the REST endpoints) comes from static reverse engineering of LINE for
macOS and has not been checked against the live server.
[`tests/LIVE_TESTING.md`](tests/LIVE_TESTING.md) lists those guesses and how
to test them on a real account. Reports of what works and what doesn't are
welcome.

## Not ported

- VoIP media (`client/features/call/**` in LINEJS: SRTP, ICE, Opus, Planet)
  and the `@evex/linejs-agent` package.
- The LINEJS docs site and its IDL and APK tooling (`scripts/`).
  `resources/line.thrift` is LINEJS's IDL plus the methods listed above,
  and every other Thrift method in the LINE Android 26.x app (callable
  through `Service::call`, without typed accessors).

## Development

```sh
cargo test                            # offline tests
cargo test --test live -- --ignored   # two calls to the real LINE servers, no login
cargo clippy --all-targets
```

The tests that log in to a real account are in `tests/live_auth.rs`. Read
[`tests/LIVE_TESTING.md`](tests/LIVE_TESTING.md) before running them.

## License

MIT, like LINEJS. See [LICENSE](LICENSE).
